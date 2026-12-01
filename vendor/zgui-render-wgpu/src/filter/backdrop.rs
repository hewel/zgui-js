//! Planning a `backdrop-filter`.

use zgui_geom::{Device, Rect};

use crate::filter::chain::{Chain, Step};
use crate::filter::{self, Filtered, blur};
use crate::frame::build::PlanBuilder;
use crate::frame::segment::{EncoderOp, PlannedDraw};
use crate::frame::target::TargetRef;

/// Filters the backdrop and returns any scratch copy that must survive until the composite.
///
/// A blur's downsample produces its own source for the later passes, so a blur of the composed
/// target can read the freshly drawn scene directly. A filter that composites its original input
/// (or a nested target that may only partly cover the read region) still needs a separate copy.
/// The damage must cover everything the backdrop reads in either path.
///
/// Returns `None` when the pool cannot lend the targets needed to filter the backdrop.
pub fn plan(
    builder: &mut PlanBuilder<'_>,
    beneath: TargetRef,
    chain: &Chain,
    region: Rect<i32, Device>,
    effect_bounds: Rect<i32, Device>,
) -> Option<(Filtered, Option<TargetRef>)> {
    let (steps, matrix) = chain.split();
    if beneath == TargetRef::Composed
        && let [Step::Blur(deviation)] = steps
        && let Some(blurred) = blur::plan(builder, beneath, region, region, *deviation)
    {
        return Some((
            Filtered {
                target: blurred.target,
                matrix,
                shadows: Vec::new(),
            },
            None,
        ));
    }

    let slot = builder.acquire_like(beneath, region)?;
    let captured = TargetRef::Pool(slot);
    if let Some(under) = beneath.slot()
        && !under.holds(region)
    {
        // The target beneath holds only part of the region, so the copy writes only part of the
        // capture. The rest has to read transparent, as a texel of the target beneath outside its
        // own region does. The clear removes what the previous lease left there.
        builder.begin_pass(captured, region);
        builder.draw(PlannedDraw::Clear);
        builder.end_pass();
    }
    builder.encoder(EncoderOp::Capture {
        source: beneath,
        destination: captured,
        region,
    });
    Some((
        filter::plan(builder, chain, captured, region, region, effect_bounds),
        Some(captured),
    ))
}
