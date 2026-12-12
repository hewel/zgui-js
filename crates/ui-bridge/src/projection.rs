use js_runtime::JsResult;
use js_runtime::v8_helpers::{get_prop, throw_range_error, throw_type_error};
use zgui::vocab::projection::{Effect, Mode, Projection, Spring, Transition};

use crate::js::{self, Object, S, Value};

pub(super) fn decode<'s>(s: &mut S<'s, '_>, value: Value<'s>) -> JsResult<Projection> {
    let obj = js::object(s, value, "expected a native layout projection")?;
    let mode = get_prop(s, obj, "mode")?;
    let mode = match js::string(s, mode, "expected a layout projection mode")?.as_str() {
        "position" => Mode::Position,
        "size" => Mode::Size,
        "both" => Mode::Both,
        "none" => Mode::None,
        _ => return Err(throw_type_error(s, "unknown layout projection mode")),
    };
    let spring = get_prop(s, obj, "spring")?;
    let spring = js::optional(s, spring, decode_spring)?.unwrap_or_default();
    let reduced = get_prop(s, obj, "reducedMotion")?;
    let reduced_motion = js::optional(s, reduced, js::bool)?.unwrap_or(false);
    let group = counter(s, obj, "group")?;
    let shared = get_prop(s, obj, "shared")?;
    let shared = js::optional(s, shared, |s, value| {
        js::string(s, value, "expected a shared layout identifier")
    })?;
    let identity = counter(s, obj, "identity")?;
    let transition = get_prop(s, obj, "transition")?;
    let transition = js::optional(s, transition, decode_transition)?;
    Ok(Projection {
        mode,
        spring,
        reduced_motion,
        group,
        shared,
        identity,
        transition,
    })
}

fn decode_spring<'s>(s: &mut S<'s, '_>, value: Value<'s>) -> JsResult<Spring> {
    let obj = js::object(s, value, "expected layout spring options")?;
    let defaults = Spring::default();
    let precision = number(s, obj, "precision")?.unwrap_or(defaults.precision);
    let spring = Spring {
        stiffness: number(s, obj, "stiffness")?.unwrap_or(defaults.stiffness),
        damping: number(s, obj, "damping")?.unwrap_or(defaults.damping),
        mass: number(s, obj, "mass")?.unwrap_or(defaults.mass),
        precision,
        velocity_precision: number(s, obj, "velocityPrecision")?.unwrap_or(precision),
    };
    if ![
        spring.stiffness / spring.mass,
        spring.damping / spring.mass,
        spring.mass,
        spring.precision,
        spring.velocity_precision,
    ]
    .into_iter()
    .all(|n| n.is_finite() && n > 0.0)
    {
        return Err(throw_range_error(
            s,
            "layout spring options must produce finite positive rates and thresholds",
        ));
    }
    Ok(spring)
}

fn decode_transition<'s>(s: &mut S<'s, '_>, value: Value<'s>) -> JsResult<Transition> {
    let obj = js::object(s, value, "expected a layout content transition")?;
    let revision = counter(s, obj, "revision")?;
    let effect = get_prop(s, obj, "effect")?;
    let effect = match js::string(s, effect, "expected a layout content effect")?.as_str() {
        "fade" => Effect::Fade,
        "fade-through" => Effect::FadeThrough,
        "slide" => Effect::Slide,
        "instant" => Effect::Instant,
        _ => return Err(throw_type_error(s, "unknown layout content effect")),
    };
    let dx = number(s, obj, "dx")?.unwrap_or_default() as f32;
    let dy = number(s, obj, "dy")?.unwrap_or_default() as f32;
    let duration_ms = number(s, obj, "durationMs")?.unwrap_or_default();
    if !dx.is_finite() || !dy.is_finite() || !duration_ms.is_finite() || duration_ms < 0.0 {
        return Err(throw_range_error(
            s,
            "layout content transitions require finite CSS offsets and a nonnegative duration",
        ));
    }
    Ok(Transition {
        revision,
        effect,
        dx,
        dy,
        duration_ms,
    })
}

fn number<'s>(s: &mut S<'s, '_>, obj: Object<'s>, key: &str) -> JsResult<Option<f64>> {
    let value = get_prop(s, obj, key)?;
    js::optional(s, value, |s, value| {
        js::as_number(value).ok_or_else(|| throw_type_error(s, "expected a number"))
    })
}

fn counter<'s>(s: &mut S<'s, '_>, obj: Object<'s>, key: &str) -> JsResult<u64> {
    const MAX_SAFE_INTEGER: f64 = 9_007_199_254_740_991.0;
    let value = number(s, obj, key)?.unwrap_or_default();
    if !(0.0..=MAX_SAFE_INTEGER).contains(&value) || value.fract() != 0.0 {
        return Err(throw_range_error(
            s,
            "projection identifiers must be nonnegative safe integers",
        ));
    }
    Ok(value as u64)
}
