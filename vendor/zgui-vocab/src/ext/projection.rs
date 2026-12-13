//! Resolved layout and content motion requested by a view.

/// Geometry axes a participant presents with a spring.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum Mode {
    /// Present movement, but use the target dimensions.
    Position,
    /// Present dimensions, but use the target position.
    Size,
    /// Present both movement and dimensions.
    #[default]
    Both,
    /// Do not project geometry. A content transition may still run.
    None,
}

/// Spring parameters in CSS pixels, seconds, and their corresponding rates.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Spring {
    /// Restoring force per unit of displacement.
    pub stiffness: f64,
    /// Damping force per unit of velocity.
    pub damping: f64,
    /// Inertial mass.
    pub mass: f64,
    /// Maximum absolute displacement at rest, in CSS pixels.
    pub precision: f64,
    /// Maximum absolute speed at rest, in CSS pixels per second.
    pub velocity_precision: f64,
}

impl Default for Spring {
    fn default() -> Self {
        Self {
            stiffness: 170.0,
            damping: 26.0,
            mass: 1.0,
            precision: 0.001,
            velocity_precision: 0.001,
        }
    }
}

/// Content presentation selected on keyed replacement.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Effect {
    /// Fade incoming and outgoing content together.
    Fade,
    /// Fade out, then fade in.
    FadeThrough,
    /// Translate incoming and outgoing content in the same direction.
    Slide,
    /// Immediately replace outgoing content.
    Instant,
}

/// A stable element's latest keyed content replacement.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Transition {
    /// Monotonic content revision of this element, unchanged by policy or layout edits.
    pub revision: u64,
    /// How incoming and outgoing content are presented.
    pub effect: Effect,
    /// Initial incoming translation on the horizontal axis, in CSS pixels.
    pub dx: f32,
    /// Initial incoming translation on the vertical axis, in CSS pixels.
    pub dy: f32,
    /// Duration of the entire replacement, in milliseconds.
    pub duration_ms: f64,
}

/// Opt-in layout and optional keyed content motion for one element.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Projection {
    /// Which geometry axes this element presents.
    pub mode: Mode,
    /// Spring parameters for geometry.
    pub spring: Spring,
    /// Whether to immediately apply target geometry and content.
    pub reduced_motion: bool,
    /// Document-local shared-element scope; zero means no group.
    pub group: u64,
    /// Shared-element identifier within the group, if registered for matching.
    pub shared: Option<String>,
    /// Per-element reset token, with zero representing the default identity.
    pub identity: u64,
    /// Keyed content presentation, if the element is a transition slot.
    pub transition: Option<Transition>,
}
