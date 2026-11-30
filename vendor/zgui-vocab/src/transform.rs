//! Imperative 2D transform overrides applied without restyling or relayout.

/// An imperative 2D translate + uniform scale override applied directly to a node's coordinate system.
///
/// The transform applies `scale` then translates by `(x, y)` in CSS pixels about the element's
/// resolved `transform-origin`, matching CSS `transform: translate(x, y) scale(scale)`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TransformOverride {
    /// Horizontal translation in CSS pixels.
    pub x: f32,
    /// Vertical translation in CSS pixels.
    pub y: f32,
    /// Uniform scale factor (strictly positive and finite).
    pub scale: f32,
}

impl TransformOverride {
    /// Creates an imperative transform override when all fields are finite and `scale > 0.0`.
    pub fn new(x: f32, y: f32, scale: f32) -> Option<Self> {
        (x.is_finite() && y.is_finite() && scale.is_finite() && scale > 0.0)
            .then_some(Self { x, y, scale })
    }
}

#[cfg(test)]
mod tests {
    use super::TransformOverride;

    #[test]
    fn transform_override_rejects_non_finite_or_non_positive_scale() {
        assert!(TransformOverride::new(10.0, -5.0, 2.0).is_some());
        assert!(TransformOverride::new(f32::NAN, 0.0, 1.0).is_none());
        assert!(TransformOverride::new(0.0, f32::INFINITY, 1.0).is_none());
        assert!(TransformOverride::new(0.0, 0.0, 0.0).is_none());
        assert!(TransformOverride::new(0.0, 0.0, -1.0).is_none());
    }
}
