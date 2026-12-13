use std::sync::Arc;

use ibex_vm::host::{HostClock, HostEnv, HostTimeZone, NamedTimeZone};
use icu_locale::{Locale, LocaleCanonicalizer, locale};
use jiff::{
    Timestamp,
    tz::{AmbiguousOffset, TimeZone, TimeZoneDatabase},
};

use crate::js::Scope;

// Ask Jiff for its cached system zone on each lookup so long-running shells
// can pick up a changed system configuration without freezing today's offset.
const SYSTEM: HostTimeZone = HostTimeZone {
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

/// Canonical desktop locale shared by Intl and the host's locale services.
#[must_use]
pub fn system_locale() -> Locale {
    ["LC_ALL", "LC_TIME", "LANG"]
        .into_iter()
        .filter_map(|key| std::env::var(key).ok())
        .find(|value| !value.is_empty())
        .and_then(|value| {
            let tag = value.split(['.', '@']).next()?.replace('_', "-");
            if matches!(tag.as_str(), "C" | "POSIX") {
                return None;
            }
            let mut locale = Locale::try_from_str(&tag).ok()?;
            LocaleCanonicalizer::new_common().canonicalize(&mut locale);
            Some(locale)
        })
        .unwrap_or(locale!("en-US"))
}

fn intl_zone(zone: TimeZone) -> NamedTimeZone {
    let name = match zone.primary_iana_name().or_else(|| zone.iana_name()) {
        Some(name) => name.to_owned(),
        None => zone.to_offset(Timestamp::now()).to_string(),
    };
    NamedTimeZone {
        name,
        offset_at: Box::new(move |ms| zone.to_offset(timestamp(ms)).seconds()),
    }
}

fn named_zone(name: &str, db: &TimeZoneDatabase) -> Option<NamedTimeZone> {
    // Let Ibex handle UTC aliases and numeric offsets without a tzdb lookup.
    if name.eq_ignore_ascii_case("UTC") || name.starts_with(['+', '-']) {
        return None;
    }
    db.get(name).ok().map(intl_zone)
}

pub(crate) fn install(env: &mut HostEnv) {
    env.default_locale = system_locale().to_string();
    env.time_zone = Some(SYSTEM);
    env.intl_time_zone = Some(|name| match name {
        Some(name) => named_zone(name, jiff::tz::db()),
        None => Some(intl_zone(TimeZone::system())),
    });
}

/// Pin Date and Intl to en-US/UTC and use the same optional virtual clock for both.
pub fn set_preview_time(s: &mut Scope<'_, '_>, now: Option<Arc<dyn Fn() -> i64 + Send + Sync>>) {
    let env = s.vm.host_env_mut();
    env.clock = now.map_or(HostClock::System, HostClock::Callback);
    "en-US".clone_into(&mut env.default_locale);
    env.time_zone = None;
    env.tz_offset_minutes = 0;
    env.intl_time_zone = Some(|name| named_zone(name?, &TimeZoneDatabase::bundled()));
}
