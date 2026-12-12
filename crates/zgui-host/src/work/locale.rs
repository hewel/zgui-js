//! Synchronous locale and civil-time calls scoped to an active Work generation.

use std::{
    fmt::Display,
    rc::{Rc, Weak},
};

use host_services::locale::{
    CalendarLabelWidth, CollationSensitivity, DateTimeStyle, FormatDateTimeOptions, LocaleCollator,
    ZonedDuration, zone_name,
};
use icu_locale_core::preferences::extensions::unicode::keywords::HourCycle;
use jiff::{ZonedDateTime, civil::DateTime, tz::Disambiguation};
use js_runtime::{
    JsResult, PendingException,
    helpers::{alloc_string, alloc_uint32_array, get_prop, throw_range_error, throw_type_error},
    js,
};

use super::{
    Work, expect_array, expect_bool, expect_object, expect_string, install_fn, optional_string,
    owner, set_array_index, set_prop, string_to_utf8,
};

const MAX_COLLATION_VALUES: u32 = 100_000;
const MAX_COLLATION_BYTES: usize = 8 * 1024 * 1024;

impl Work {
    pub(super) fn install_locale<'s>(
        self: &Rc<Self>,
        s: &mut js::Scope<'s, '_>,
        services: js::Local<'s, js::Object>,
    ) -> JsResult<()> {
        let weak = Rc::downgrade(self);
        install_fn(s, services, "getSystemTimeZone", move |s, _| {
            let work = active(&weak, s)?;
            Ok(alloc_string(s, work.locale.system_time_zone())?.into())
        })?;
        let weak = Rc::downgrade(self);
        install_fn(s, services, "getSystemLocale", move |s, _| {
            let work = active(&weak, s)?;
            Ok(alloc_string(s, &work.locale.system_locale())?.into())
        })?;
        let weak = Rc::downgrade(self);
        install_fn(s, services, "isValidTimeZone", move |s, args| {
            let time_zone = expect_string(s, args.get(0))?;
            let valid = active(&weak, s)?.locale.is_valid_time_zone(&time_zone);
            Ok(js::Boolean::new(s, valid).into())
        })?;
        let weak = Rc::downgrade(self);
        install_fn(s, services, "toZonedDateTime", move |s, args| {
            let time_zone = optional_string(s, args.get(1))?;
            let work = active(&weak, s)?;
            let epoch = integer(s, args.get(0), "epochMs")?;
            let zoned = work
                .locale
                .to_zoned(epoch, time_zone.as_deref())
                .map_err(|error| range_error(s, &error))?;
            Ok(zoned_parts(s, &zoned)?.into())
        })?;
        let weak = Rc::downgrade(self);
        install_fn(s, services, "fromZonedDateTime", move |s, args| {
            let parts = expect_object(s, args.get(0))?;
            let time_zone = optional_string(s, args.get(1))?;
            let options = optional_options(s, args.get(2))?;
            let work = active(&weak, s)?;
            let civil = civil_datetime(s, parts)?;
            let disambiguation = disambiguation(s, options)?;
            let epoch = work
                .locale
                .from_zoned(civil, time_zone.as_deref(), disambiguation)
                .map_err(|error| range_error(s, &error))?;
            Ok(js::Number::new(s, epoch as f64).into())
        })?;
        let weak = Rc::downgrade(self);
        install_fn(s, services, "addZonedDuration", move |s, args| {
            let duration = expect_object(s, args.get(1))?;
            let options = optional_options(s, args.get(2))?;
            let work = active(&weak, s)?;
            let epoch = integer(s, args.get(0), "epochMs")?;
            let duration = ZonedDuration {
                years: integer_field(s, duration, "years", Some(0))?,
                months: integer_field(s, duration, "months", Some(0))?,
                weeks: integer_field(s, duration, "weeks", Some(0))?,
                days: integer_field(s, duration, "days", Some(0))?,
                hours: integer_field(s, duration, "hours", Some(0))?,
                minutes: integer_field(s, duration, "minutes", Some(0))?,
                seconds: integer_field(s, duration, "seconds", Some(0))?,
                milliseconds: integer_field(s, duration, "milliseconds", Some(0))?,
            };
            let time_zone = option_string(s, options, "timeZone")?;
            let disambiguation = disambiguation(s, options)?;
            let epoch = work
                .locale
                .add_zoned_duration(epoch, duration, time_zone.as_deref(), disambiguation)
                .map_err(|error| range_error(s, &error))?;
            Ok(js::Number::new(s, epoch as f64).into())
        })?;
        let weak = Rc::downgrade(self);
        install_fn(s, services, "formatDateTime", move |s, args| {
            let options = optional_options(s, args.get(1))?;
            let work = active(&weak, s)?;
            let locale = option_string(s, options, "locale")?;
            let time_zone = option_string(s, options, "timeZone")?;
            let hour_cycle = option_string(s, options, "hourCycle")?;
            let hour_cycle = match hour_cycle.as_deref() {
                None => None,
                Some("h12") => Some(HourCycle::H12),
                Some("h23") => Some(HourCycle::H23),
                _ => return Err(throw_range_error(s, "invalid hourCycle")),
            };
            let options = FormatDateTimeOptions {
                locale: locale.as_deref(),
                time_zone: time_zone.as_deref(),
                date_style: style(s, options, "dateStyle")?,
                time_style: style(s, options, "timeStyle")?,
                hour_cycle,
            };
            let epoch = integer(s, args.get(0), "epochMs")?;
            let formatted = work
                .locale
                .format_date_time(epoch, &options)
                .map_err(|error| range_error(s, &error))?;
            Ok(alloc_string(s, &formatted)?.into())
        })?;
        let weak = Rc::downgrade(self);
        install_fn(s, services, "getCalendarLabels", move |s, args| {
            let options = optional_options(s, args.get(0))?;
            let work = active(&weak, s)?;
            let locale = option_string(s, options, "locale")?;
            let width = option_string(s, options, "width")?;
            let width = match width.as_deref() {
                None | Some("long") => CalendarLabelWidth::Long,
                Some("short") => CalendarLabelWidth::Short,
                Some("narrow") => CalendarLabelWidth::Narrow,
                _ => return Err(throw_range_error(s, "invalid calendar label width")),
            };
            let labels = work
                .locale
                .calendar_labels(locale.as_deref(), width)
                .map_err(|error| range_error(s, &error))?;
            let result = js::Object::new(s)?;
            let locale = alloc_string(s, &labels.locale)?;
            set_prop(s, result, "locale", locale.into())?;
            let months = label_array(s, &labels.months)?;
            set_prop(s, result, "months", months.into())?;
            let weekdays = label_array(s, &labels.weekdays)?;
            set_prop(s, result, "weekdays", weekdays.into())?;
            let first = js::Integer::new(s, i32::from(labels.first_day_of_week));
            set_prop(s, result, "firstDayOfWeek", first.into())?;
            Ok(result.into())
        })?;
        let weak = Rc::downgrade(self);
        install_fn(s, services, "compareStrings", move |s, args| {
            let left = expect_string(s, args.get(0))?;
            let right = expect_string(s, args.get(1))?;
            let options = optional_options(s, args.get(2))?;
            let work = active(&weak, s)?;
            let collator = collator(&work, s, options)?;
            Ok(js::Integer::new(s, collator.compare(&left, &right) as i32).into())
        })?;
        let weak = Rc::downgrade(self);
        install_fn(s, services, "collatorSortIndices", move |s, args| {
            let values = expect_array(s, args.get(0))?;
            let options = optional_options(s, args.get(1))?;
            let work = active(&weak, s)?;
            let collator = collator(&work, s, options)?;
            let count = values.length(s);
            if count > MAX_COLLATION_VALUES {
                return Err(throw_range_error(
                    s,
                    "collation batch exceeds 100,000 strings",
                ));
            }
            let mut remaining = MAX_COLLATION_BYTES;
            let indices = collator.sort_indices(count, |index| {
                let value = values.get_index(s, index).ok_or(PendingException)?;
                let text = js::Local::<js::String>::try_from(value)
                    .map_err(|_| throw_type_error(s, "expected a string"))?;
                let len = text.utf8_length(s);
                remaining = remaining.checked_sub(len).ok_or_else(|| {
                    throw_range_error(s, "collation batch exceeds 8 MiB of UTF-8")
                })?;
                string_to_utf8(s, text)
            })?;
            Ok(alloc_uint32_array(s, &indices)?.into())
        })
    }
}

fn label_array<'s>(
    s: &mut js::Scope<'s, '_>,
    labels: &[String],
) -> JsResult<js::Local<'s, js::Array>> {
    let len = i32::try_from(labels.len())
        .map_err(|_| throw_range_error(s, "too many calendar labels"))?;
    let array = js::Array::new(s, len)?;
    for (index, label) in (0..).zip(labels) {
        let label = alloc_string(s, label)?;
        set_array_index(s, array, index, label.into())?;
    }
    Ok(array)
}

fn active(weak: &Weak<Work>, s: &mut js::Scope<'_, '_>) -> JsResult<Rc<Work>> {
    let work = owner(weak, s)?;
    work.require_creation(s)?;
    Ok(work)
}

fn range_error(s: &mut js::Scope<'_, '_>, error: &impl Display) -> PendingException {
    throw_range_error(s, &error.to_string())
}

fn optional_options<'s>(
    s: &mut js::Scope<'s, '_>,
    value: js::Local<'s, js::Value>,
) -> JsResult<Option<js::Local<'s, js::Object>>> {
    if value.is_null_or_undefined() {
        Ok(None)
    } else {
        expect_object(s, value).map(Some)
    }
}

fn option_string<'s>(
    s: &mut js::Scope<'s, '_>,
    options: Option<js::Local<'s, js::Object>>,
    key: &str,
) -> JsResult<Option<String>> {
    let Some(options) = options else {
        return Ok(None);
    };
    let value = get_prop(s, options, key)?;
    optional_string(s, value)
}

fn style<'s>(
    s: &mut js::Scope<'s, '_>,
    options: Option<js::Local<'s, js::Object>>,
    name: &str,
) -> JsResult<Option<DateTimeStyle>> {
    match option_string(s, options, name)?.as_deref() {
        None => Ok(None),
        Some("full") => Ok(Some(DateTimeStyle::Full)),
        Some("long") => Ok(Some(DateTimeStyle::Long)),
        Some("medium") => Ok(Some(DateTimeStyle::Medium)),
        Some("short") => Ok(Some(DateTimeStyle::Short)),
        _ => Err(throw_range_error(s, &format!("invalid {name}"))),
    }
}

fn collator<'s>(
    work: &Work,
    s: &mut js::Scope<'s, '_>,
    options: Option<js::Local<'s, js::Object>>,
) -> JsResult<LocaleCollator> {
    let locale = option_string(s, options, "locale")?;
    let numeric = if let Some(options) = options {
        let numeric = get_prop(s, options, "numeric")?;
        if numeric.is_null_or_undefined() {
            None
        } else {
            Some(expect_bool(s, numeric)?)
        }
    } else {
        None
    };
    let sensitivity = option_string(s, options, "sensitivity")?;
    let sensitivity = match sensitivity.as_deref() {
        None | Some("variant") => CollationSensitivity::Variant,
        Some("base") => CollationSensitivity::Base,
        Some("accent") => CollationSensitivity::Accent,
        Some("case") => CollationSensitivity::Case,
        _ => return Err(throw_range_error(s, "invalid collator sensitivity")),
    };
    work.locale
        .collator(locale.as_deref(), numeric, sensitivity)
        .map_err(|error| range_error(s, &error))
}

fn disambiguation<'s>(
    s: &mut js::Scope<'s, '_>,
    options: Option<js::Local<'s, js::Object>>,
) -> JsResult<Disambiguation> {
    match option_string(s, options, "disambiguation")?.as_deref() {
        None | Some("compatible") => Ok(Disambiguation::Compatible),
        Some("earlier") => Ok(Disambiguation::Earlier),
        Some("later") => Ok(Disambiguation::Later),
        Some("reject") => Ok(Disambiguation::Reject),
        _ => Err(throw_range_error(s, "invalid disambiguation")),
    }
}

fn integer(
    s: &mut js::Scope<'_, '_>,
    value: js::Local<'_, js::Value>,
    name: &str,
) -> JsResult<i64> {
    const MAX_SAFE: f64 = crate::assets::MAX_SAFE_ID as f64;
    let value = js::Local::<js::Number>::try_from(value)
        .ok()
        .map(|number| number.value())
        .filter(|value| value.fract() == 0.0 && value.abs() <= MAX_SAFE)
        .ok_or_else(|| throw_range_error(s, &format!("{name} must be a safe integer")))?;
    Ok(value as i64)
}

fn integer_field<'s, T: TryFrom<i64>>(
    s: &mut js::Scope<'s, '_>,
    input: js::Local<'s, js::Object>,
    name: &str,
    default: Option<i64>,
) -> JsResult<T> {
    let value = get_prop(s, input, name)?;
    let value = match default {
        Some(value_if_missing) if value.is_undefined() => value_if_missing,
        _ => integer(s, value, name)?,
    };
    T::try_from(value).map_err(|_| throw_range_error(s, &format!("{name} is out of range")))
}

fn civil_datetime<'s>(
    s: &mut js::Scope<'s, '_>,
    parts: js::Local<'s, js::Object>,
) -> JsResult<DateTime> {
    let millisecond: i16 = integer_field(s, parts, "millisecond", Some(0))?;
    if !(0..=999).contains(&millisecond) {
        return Err(throw_range_error(s, "millisecond is out of range"));
    }
    DateTime::new(
        integer_field(s, parts, "year", None)?,
        integer_field(s, parts, "month", None)?,
        integer_field(s, parts, "day", None)?,
        integer_field(s, parts, "hour", Some(0))?,
        integer_field(s, parts, "minute", Some(0))?,
        integer_field(s, parts, "second", Some(0))?,
        i32::from(millisecond) * 1_000_000,
    )
    .map_err(|error| range_error(s, &error))
}

fn zoned_parts<'s>(
    s: &mut js::Scope<'s, '_>,
    zoned: &ZonedDateTime,
) -> JsResult<js::Local<'s, js::Object>> {
    let result = js::Object::new(s)?;
    let zone = zoned.time_zone();
    let offset = zone.to_offset_info(zoned.timestamp());
    for (key, number) in [
        ("year", i32::from(zoned.year())),
        ("month", i32::from(zoned.month())),
        ("day", i32::from(zoned.day())),
        ("hour", i32::from(zoned.hour())),
        ("minute", i32::from(zoned.minute())),
        ("second", i32::from(zoned.second())),
        ("millisecond", i32::from(zoned.millisecond())),
        (
            "dayOfWeek",
            i32::from(zoned.weekday().to_monday_one_offset()),
        ),
        ("offsetSeconds", offset.offset().seconds()),
    ] {
        let number = js::Integer::new(s, number);
        set_prop(s, result, key, number.into())?;
    }
    let in_dst = js::Boolean::new(s, offset.dst().is_dst());
    set_prop(s, result, "inDst", in_dst.into())?;
    let zone = alloc_string(s, zone_name(zone))?;
    set_prop(s, result, "timeZone", zone.into())?;
    let abbreviation = alloc_string(s, offset.abbreviation())?;
    set_prop(s, result, "zoneAbbreviation", abbreviation.into())?;
    let days = js::Integer::new(s, i32::from(zoned.days_in_month()));
    set_prop(s, result, "daysInMonth", days.into())?;
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use js_runtime::{DiagnosticKind, JsRuntime, MIN_MEMORY_LIMIT_BYTES, RuntimeLimits};

    #[test]
    fn indices_preserve_values_and_report_backing_store_quota_denial() {
        let mut runtime = JsRuntime::new(RuntimeLimits {
            memory_limit_bytes: MIN_MEMORY_LIMIT_BYTES,
            ..RuntimeLimits::default()
        })
        .unwrap();
        runtime
            .with_context(|s| {
                let empty = alloc_uint32_array(s, &[])?;
                assert_eq!(empty.byte_length(s), 0);
                let array = alloc_uint32_array(s, &[7, u32::MAX])?;
                let value: js::Local<'_, js::Value> = array.into();
                let object = js::Local::<js::Object>::try_from(value).unwrap();
                assert_eq!(get_prop(s, object, "length")?.uint32_value(s), Some(2));
                assert_eq!(object.get_index(s, 0).unwrap().uint32_value(s), Some(7));
                assert_eq!(
                    object.get_index(s, 1).unwrap().uint32_value(s),
                    Some(u32::MAX)
                );
                Ok(())
            })
            .unwrap();

        let bytes = runtime.memory_limit_bytes() - 2 * 1024 * 1024;
        runtime
            .evaluate_script(&format!(
                "globalThis.held = new ArrayBuffer({bytes}); 'held'"
            ))
            .unwrap();
        let diag = runtime
            .with_context(|s| alloc_uint32_array(s, &vec![0; 512 * 1024]).map(|_| ()))
            .unwrap_err();
        assert_eq!(diag.kind, DiagnosticKind::Engine);
        assert_eq!(
            diag.message,
            "out of memory: ArrayBuffer allocation limit exceeded"
        );
    }
}
