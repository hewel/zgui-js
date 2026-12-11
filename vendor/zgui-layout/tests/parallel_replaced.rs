//! A pooled layout sizes an inline replaced box the way a serial one does.
//!
//! The fixture is a column of flex cells, each holding a block that holds one `inline-block`
//! replaced box of a CSS size. That is an icon inside a table cell. The measurer forks, so the
//! pooled pass lays the cells out on workers with their own measurers.

mod support;

use support::mono::MonoShaper;
use support::{Element, Fixture};
use zgui_layout::FormattingContext;
use zgui_layout::NaturalSize;
use zgui_layout::measure::{
    MeasureContent, MeasureRequest, Measured, ShapedSummary, WorkerMeasure,
};
use zgui_layout::style::DeviceStyle;
use zgui_layout::text::Paragraphs;
use zgui_layout::tree::LayoutTree;
use zgui_layout::tree::parallel::LayoutPool;
use zgui_layout::tree::store::LayoutStore;
use zgui_text::{BreakRequest, BrokenParagraph, ClusterRun, ParagraphContent, ParagraphKey};

/// How many cells the fixture holds.
const CELLS: usize = 320;

/// The measurer a window runs: a shaper that forks, and natural sizes for replaced content.
struct Forking(Paragraphs<MonoShaper, NaturalSize>);

impl zgui_text::ShapedClusters for Forking {
    fn visit_clusters(
        &self,
        paragraph: ParagraphKey,
        line: u16,
        visit: &mut dyn FnMut(ClusterRun<'_>),
    ) {
        self.0.visit_clusters(paragraph, line, visit);
    }
}

impl MeasureContent for Forking {
    fn measure(&mut self, request: MeasureRequest<'_>) -> Measured {
        self.0.measure(request)
    }

    fn shape(&mut self, content: &ParagraphContent<'_>) -> ShapedSummary {
        self.0.shape(content)
    }

    fn shape_keyed(&mut self, key: ParagraphKey, content: &ParagraphContent<'_>) -> ShapedSummary {
        self.0.shape_keyed(key, content)
    }

    fn shape_variant(
        &mut self,
        base: ParagraphKey,
        variant: ParagraphKey,
        content: &ParagraphContent<'_>,
    ) -> Option<ShapedSummary> {
        self.0.shape_variant(base, variant, content)
    }

    fn break_lines(&mut self, key: ParagraphKey, request: &BreakRequest<'_>) -> BrokenParagraph {
        self.0.break_lines(key, request)
    }

    fn breaks_reflect(&self, key: ParagraphKey) -> Option<zgui_text_style::BreakingKey> {
        self.0.breaks_reflect(key)
    }

    fn strut(&mut self, style: &zgui_text_style::TextStyle) -> zgui_text::StrutMetrics {
        self.0.strut(style)
    }

    fn paint_slot(&mut self, paint: &zgui_text_style::TextPaint) -> zgui_text::Brush {
        self.0.paint_slot(paint)
    }

    fn fork_measurer(&mut self, owned: &[ParagraphKey]) -> Option<Box<dyn WorkerMeasure>> {
        self.0
            .fork_worker(owned)
            .map(|worker| Box::new(worker) as Box<dyn WorkerMeasure>)
    }

    fn fork_measurer_shared(
        &mut self,
        owned: &[ParagraphKey],
        shared: &[ParagraphKey],
    ) -> Option<Box<dyn WorkerMeasure>> {
        self.0
            .fork_worker_shared(owned, shared)
            .map(|worker| Box::new(worker) as Box<dyn WorkerMeasure>)
    }

    fn absorb_measurer(&mut self, worker: Box<dyn WorkerMeasure>) {
        let worker = worker
            .into_any()
            .downcast::<Paragraphs<MonoShaper, NaturalSize>>()
            .expect("a fork comes back to the measurer that made it");
        self.0.absorb_worker(*worker);
    }
}

/// The column of cells.
fn fixture() -> Fixture {
    let cells = (0..CELLS)
        .map(|_| {
            Element::new("cell").children(vec![
                Element::new("mark").children(vec![Element::new("picture").image(24.0, 24.0)]),
            ])
        })
        .collect();
    Fixture::with_natural_size(
        Element::new("root").children(cells),
        "root { display: flex; flex-direction: column; width: 400px }
         cell { display: flex; align-items: center; justify-content: center; min-height: 26px }
         mark { display: block }
         picture { display: inline-block; width: 14px; height: 14px }",
        (24.0, 24.0),
    )
}

/// The size of every replaced box, in key order.
fn pictures(pool: Option<&LayoutPool>) -> Vec<(f32, f32)> {
    let fixture = fixture();
    let mut store: LayoutStore = fixture.box_tree();
    let mut content = Forking(Paragraphs::with_replaced(
        MonoShaper::default(),
        NaturalSize,
    ));
    if let Some(pool) = pool {
        // The window's order: the dirty inline contexts are flattened and shaped first.
        let jobs = {
            let mut tree = LayoutTree::new(&mut store, &mut content, DeviceStyle::default());
            zgui_layout::text::preshape::collect(&mut tree)
        };
        content.0.pre_shape(&jobs.contents(), pool);
    }
    {
        let mut tree = LayoutTree::new(&mut store, &mut content, DeviceStyle::default());
        if let Some(pool) = pool {
            tree = tree.with_parallel(pool);
        }
        let before = zgui_profile::counter::snapshot().layout_batches_distributed;
        assert!(tree.layout_viewport(800.0, 600.0));
        if pool.is_some() {
            assert!(
                zgui_profile::counter::snapshot().layout_batches_distributed > before,
                "the pooled pass distributed no batch"
            );
        }
    }
    let mut keys = store.keys();
    keys.sort_unstable();
    keys.into_iter()
        .filter(|&key| store.node(key).fc == FormattingContext::Replaced)
        .map(|key| {
            let layout = store.layout_of(key).expect("laid out");
            (layout.size.width.0, layout.size.height.0)
        })
        .collect()
}

fn exclusive() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    LOCK.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[test]
fn a_pooled_layout_sizes_inline_replaced_boxes_as_a_serial_one_does() {
    let _guard = exclusive();
    let serial = pictures(None);
    assert_eq!(serial.len(), CELLS);
    assert!(
        serial.iter().all(|&size| size == (14.0, 14.0)),
        "{serial:?}"
    );
    let pool = LayoutPool::new(4);
    let pooled = pictures(Some(&pool));
    assert_eq!(pooled, serial);
}

#[test]
fn shared_paragraphs_across_eight_workers_reshape_zero_times_on_cold_and_warm_resize() {
    let _guard = exclusive();

    const LABELS: [&str; 4] = [
        "ACTIVE",
        "Inspect pipeline status and throughput details",
        "PENDING",
        "Open diagnostics drawer for regional worker cluster",
    ];
    let build_rows = || {
        let rows = (0..CELLS)
            .map(|i| {
                Element::new("row").children(vec![
                    Element::new("badge").text(LABELS[(i * 2) % LABELS.len()]),
                    Element::new("summary").text(LABELS[(i * 2 + 1) % LABELS.len()]),
                ])
            })
            .collect();
        Fixture::new(
            Element::new("root").children(rows),
            "root { display: flex; flex-direction: column; width: 100% }
             row { display: flex; align-items: flex-start; gap: 8px; width: 100% }
             badge { display: block; width: 90px }
             summary { display: block; flex: 1 }",
        )
    };

    let run = |pool: Option<&LayoutPool>| -> (Vec<(u32, [u32; 4])>, u64, u64) {
        let fixture = build_rows();
        let mut store: LayoutStore = fixture.box_tree();
        let mut content = Forking(Paragraphs::with_replaced(
            MonoShaper::default(),
            NaturalSize,
        ));
        if let Some(pool) = pool {
            let jobs = {
                let mut tree = LayoutTree::new(&mut store, &mut content, DeviceStyle::default());
                zgui_layout::text::preshape::collect(&mut tree)
            };
            content.0.pre_shape(&jobs.contents(), pool);
        }
        let cold_shapes;
        let warm_shapes;
        {
            let mut tree = LayoutTree::new(&mut store, &mut content, DeviceStyle::default());
            if let Some(pool) = pool {
                tree = tree.with_parallel(pool);
            }
            let before_cold = zgui_profile::counter::snapshot();
            assert!(tree.layout_viewport(420.0, 600.0));
            let cold_delta = before_cold.delta(&zgui_profile::counter::snapshot());
            if pool.is_some() {
                assert!(
                    cold_delta.layout_batches_distributed > 0,
                    "8-worker cold pass did not distribute"
                );
            }
            cold_shapes = cold_delta.text_shaped;

            let before_warm = zgui_profile::counter::snapshot();
            assert!(tree.layout_viewport(240.0, 600.0));
            let warm_delta = before_warm.delta(&zgui_profile::counter::snapshot());
            if pool.is_some() {
                assert!(
                    warm_delta.layout_batches_distributed > 0,
                    "8-worker warm resize did not distribute"
                );
            }
            warm_shapes = warm_delta.text_shaped;
        }
        let mut keys = store.keys();
        keys.sort_unstable();
        let snap = keys
            .into_iter()
            .filter_map(|key| {
                let layout = store.layout_of(key)?;
                Some((
                    key.index(),
                    [
                        layout.origin.x.0.to_bits(),
                        layout.origin.y.0.to_bits(),
                        layout.size.width.0.to_bits(),
                        layout.size.height.0.to_bits(),
                    ],
                ))
            })
            .collect();
        (snap, cold_shapes, warm_shapes)
    };

    let (serial, _, serial_warm_shapes) = run(None);
    assert_eq!(serial_warm_shapes, 0);

    let pool = LayoutPool::new(8);
    let (pooled, pooled_cold_shapes, pooled_warm_shapes) = run(Some(&pool));
    assert_eq!(
        pooled_cold_shapes, 0,
        "pre-shaped shared paragraphs must not be reshaped by starved workers during cold layout"
    );
    assert_eq!(
        pooled_warm_shapes, 0,
        "warm shared paragraphs must be cloned across 8 workers with zero reshaping on resize"
    );
    assert_eq!(pooled, serial, "8-worker shared-paragraph resize diverged from serial");
}
