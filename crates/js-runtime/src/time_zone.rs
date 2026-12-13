use ibex_vm::host::HostTimeZone;
use jiff::{
    Timestamp,
    tz::{AmbiguousOffset, TimeZone},
};

use crate::js::Scope;

// Ask Jiff for its cached system zone on each lookup so long-running shells
// can pick up a changed system configuration without freezing today's offset.
pub(crate) const SYSTEM: HostTimeZone = HostTimeZone {
    offset_at: |ms| TimeZone::system().to_offset(timestamp(ms)).seconds(),
    offset_for_local: |ms| {
        let civil = TimeZone::UTC.to_datetime(timestamp(ms));
        let local = TimeZone::system().to_ambiguous_timestamp(civil);
        // ECMAScript chooses the earlier instant in a fold and skips forward
        // across a gap. Both use the offset preceding the transition.
        match local.offset() {
            AmbiguousOffset::Unambiguous { offset } => offset.seconds(),
            AmbiguousOffset::Gap { before, .. } | AmbiguousOffset::Fold { before, .. } => {
                before.seconds()
            }
        }
    },
};

fn timestamp(ms: i64) -> Timestamp {
    // Date spans ±100 million days. Outside Jiff's range, look up the rules
    // in the nearest representable Gregorian cycle, preserving the weekday.
    const CYCLE_MS: i64 = 146_097 * 86_400_000;
    let min = Timestamp::MIN.as_millisecond();
    let max = Timestamp::MAX.as_millisecond();
    let ms = if ms < min {
        min + (ms - min).rem_euclid(CYCLE_MS)
    } else if ms > max {
        max - (max - ms).rem_euclid(CYCLE_MS)
    } else {
        ms
    };
    Timestamp::from_millisecond(ms).expect("timestamp within Jiff's range")
}

/// Pin JavaScript Date to UTC in a preview or package preflight realm.
pub fn set_utc_time_zone(s: &mut Scope<'_, '_>) {
    let env = s.vm.host_env_mut();
    env.time_zone = None;
    env.tz_offset_minutes = 0;
}
