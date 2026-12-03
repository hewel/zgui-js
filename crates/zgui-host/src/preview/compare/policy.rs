//! Closed, bounded v1 policy input. Thresholds apply globally to every unmasked RGBA pixel.
use std::collections::BTreeSet;

use serde::Deserialize;

use crate::{preview::Error, schema::object_struct};

pub(super) const MAX_EDGE: u32 = 16_384;
pub(super) const MAX_PIXELS: u64 = MAX_EDGE as u64 * MAX_EDGE as u64;
const MAX_POLICY_BYTES: usize = 64 * 1024;
const MAX_MASKS: usize = 256;
const MAX_CAPTURES: usize = 4096;

object_struct! {
    #[derive(PartialEq, Eq, PartialOrd, Ord)]
    #[serde(rename_all = "camelCase", deny_unknown_fields)]
    pub(super) struct CaptureKey {
        pub capture_id: String,
        pub surface: String,
    }
}

#[derive(Clone, Debug, serde::Serialize)]
#[serde(tag = "mode", rename_all = "lowercase")]
pub(super) enum CaptureSet {
    All,
    Subset { captures: Vec<CaptureKey>, reason: String },
}

#[derive(Debug)]
pub(super) struct Policy {
    pub capture_set: CaptureSet,
    pub max_pixels: u64,
    pub max_output_bytes: u64,
    pub(super) scoring: Scoring,
    pub(super) masks: Vec<Mask>,
}

#[derive(Debug)]
pub(super) enum Scoring {
    Exact,
    Tolerant { thresholds: Thresholds, review_reason: String },
}

object_struct! {
    #[serde(rename_all = "camelCase", deny_unknown_fields)]
    struct PolicyInput {
        schema_version: u32,
        mode: String,
        alpha: String,
        capture_set: CaptureSetInput,
        masks: Vec<Mask>,
        #[serde(default, deserialize_with = "present")]
        thresholds: Option<Thresholds>,
        #[serde(default, deserialize_with = "present")]
        review_reason: Option<String>,
        #[serde(default = "default_limits")]
        limits: Limits,
    }
}

object_struct! {
    #[serde(rename_all = "camelCase", deny_unknown_fields)]
    struct CaptureSetInput {
        mode: String,
        #[serde(default, deserialize_with = "present")]
        captures: Option<Vec<CaptureKey>>,
        #[serde(default, deserialize_with = "present")]
        reason: Option<String>,
    }
}

object_struct! {
    #[serde(rename_all = "camelCase", deny_unknown_fields)]
    pub(super) struct Thresholds {
        pub channel: u8,
        pub max_changed_pixels: u64,
        pub max_changed_ratio: f64,
    }
}

object_struct! {
    #[serde(rename_all = "camelCase", deny_unknown_fields)]
    pub(super) struct Mask {
        pub capture_id: String,
        pub surface: String,
        pub rect: Rect,
        pub reason: String,
    }
}

object_struct! {
    #[serde(rename_all = "camelCase", deny_unknown_fields)]
    pub(super) struct Rect {
        pub x: u32,
        pub y: u32,
        pub width: u32,
        pub height: u32,
    }
}

object_struct! {
    #[serde(rename_all = "camelCase", deny_unknown_fields)]
    struct Limits {
        max_pixels: u64,
        max_output_bytes: u64,
    }
}

fn default_limits() -> Limits {
    Limits { max_pixels: 67_108_864, max_output_bytes: 268_435_456 }
}

// Omitted optional fields are allowed; explicit null is never a policy declaration.
fn present<'de, D: serde::Deserializer<'de>, T: Deserialize<'de>>(decoder: D) -> Result<Option<T>, D::Error> {
    T::deserialize(decoder).map(Some)
}

impl Policy {
    pub fn parse(bytes: &[u8]) -> Result<Self, Error> {
        if bytes.len() > MAX_POLICY_BYTES {
            return Err(invalid("comparison policy exceeds 64 KiB"));
        }
        let input: PolicyInput = serde_json::from_slice(bytes)
            .map_err(|error| invalid(format!("invalid comparison policy: {error}")))?;
        if input.schema_version != 1 || input.alpha != "include" {
            return Err(invalid("comparison requires schemaVersion 1 and alpha include"));
        }
        if !(1..=MAX_PIXELS).contains(&input.limits.max_pixels)
            || !(1..=1_073_741_824).contains(&input.limits.max_output_bytes) {
            return Err(invalid("limits.maxPixels must be 1..=268435456 and maxOutputBytes 1..=1073741824"));
        }
        let scoring = match (input.mode.as_str(), input.thresholds, input.review_reason) {
            ("exact", None, None) => Scoring::Exact,
            ("tolerant", Some(thresholds), Some(review_reason)) => {
                validate_reason(&review_reason)?;
                if thresholds.max_changed_pixels > MAX_PIXELS
                    || !thresholds.max_changed_ratio.is_finite()
                    || !(0.0..=1.0).contains(&thresholds.max_changed_ratio) {
                    return Err(invalid("threshold budgets require maxChangedPixels <=268435456 and finite maxChangedRatio in 0..=1"));
                }
                Scoring::Tolerant { thresholds, review_reason }
            }
            _ => return Err(invalid("exact forbids thresholds/reviewReason; tolerant requires both explicit thresholds and reviewReason")),
        };
        let capture_set = match (input.capture_set.mode.as_str(), input.capture_set.captures, input.capture_set.reason) {
            ("all", None, None) => CaptureSet::All,
            ("subset", Some(captures), Some(reason)) => {
                validate_reason(&reason)?;
                if captures.is_empty() || captures.len() > MAX_CAPTURES {
                    return Err(invalid("capture subset must contain 1..=4096 unique keys"));
                }
                let mut seen = BTreeSet::new();
                for key in &captures {
                    validate_key(key)?;
                    if !seen.insert(key) { return Err(invalid("duplicate capture subset key")); }
                }
                CaptureSet::Subset { captures, reason }
            }
            _ => return Err(invalid("captureSet must be all without other fields, or subset with captures and reason")),
        };
        if input.masks.len() > MAX_MASKS { return Err(invalid("at most 256 masks are allowed")); }
        let mut masks = BTreeSet::new();
        for mask in &input.masks {
            if !safe_id(&mask.capture_id) || !safe_surface_name(&mask.surface) {
                return Err(invalid("mask captureId and surface must be valid IDs"));
            }
            validate_reason(&mask.reason)?;
            let rect = &mask.rect;
            if rect.width == 0 || rect.height == 0
                || rect.x.checked_add(rect.width).is_none_or(|end| end > MAX_EDGE)
                || rect.y.checked_add(rect.height).is_none_or(|end| end > MAX_EDGE) {
                return Err(invalid("mask rectangles must be nonempty and within the 16384-pixel native extent"));
            }
            if !masks.insert((&mask.capture_id, &mask.surface, rect.x, rect.y, rect.width, rect.height)) {
                return Err(invalid("duplicate mask selector and rectangle"));
            }
        }
        let policy = Self {
            capture_set, scoring, masks: input.masks,
            max_pixels: input.limits.max_pixels, max_output_bytes: input.limits.max_output_bytes,
        };
        if let CaptureSet::Subset { captures, .. } = &policy.capture_set {
            policy.validate_targets(&captures.iter().cloned().collect())?;
        }
        Ok(policy)
    }

    pub fn validate_targets(&self, selected: &BTreeSet<CaptureKey>) -> Result<(), Error> {
        if selected.is_empty() { return Err(invalid("comparison requires a nonempty capture set")); }
        for key in selected { validate_key(key)?; }
        if let CaptureSet::Subset { captures, .. } = &self.capture_set
            && (captures.len() != selected.len() || captures.iter().any(|key| !selected.contains(key))) {
            return Err(invalid("selected captures do not match the explicit policy subset"));
        }
        for mask in &self.masks {
            if !selected.iter().any(|key| key.capture_id == mask.capture_id && key.surface == mask.surface) {
                return Err(invalid(format!("mask targets an unknown or unselected capture: {}/{}", mask.capture_id, mask.surface)));
            }
        }
        Ok(())
    }
}

fn safe_id(value: &str) -> bool { crate::preview::scenario::safe_id(value) }
fn safe_surface_name(value: &str) -> bool { crate::preview::scenario::safe_surface_name(value) }

fn validate_key(key: &CaptureKey) -> Result<(), Error> {
    if !safe_id(&key.capture_id) || !safe_surface_name(&key.surface) {
        return Err(invalid("captureId and surface must be safe single-component identifiers of at most 128 bytes"));
    }
    Ok(())
}

fn validate_reason(reason: &str) -> Result<(), Error> {
    if reason.trim().is_empty() || reason.chars().count() > 1024 {
        return Err(invalid("review/mask/subset reason must contain 1..=1024 characters of nonblank text"));
    }
    Ok(())
}

pub(super) fn invalid(message: impl Into<String>) -> Error { Error::new("E_SCHEMA", 2, message) }

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn input() -> Value {
        json!({"schemaVersion":1,"mode":"exact","alpha":"include","captureSet":{"mode":"all"},"masks":[]})
    }
    fn parse(value: &Value) -> Result<Policy, Error> { Policy::parse(&serde_json::to_vec(value).unwrap()) }
    fn key(id: &str) -> CaptureKey { CaptureKey { capture_id: id.into(), surface: "main".into() } }

    #[test]
    fn policy_validates_modes_targets_masks_and_bounds() {
        assert_eq!(Policy::parse(br#"{"schemaVersion":1,"mode":"exact","mode":"exact","alpha":"include","captureSet":{"mode":"all"},"masks":[]}"#).unwrap_err().code, "E_SCHEMA");
        assert!(Policy::parse(&vec![b' '; MAX_POLICY_BYTES + 1]).is_err());

        // Tolerant mode requires thresholds + non-blank reviewReason + ratio in [0, 1]; exact forbids thresholds.
        let mut tolerant = input();
        tolerant["mode"] = json!("tolerant");
        assert!(parse(&tolerant).is_err());
        tolerant["thresholds"] = json!({"channel":2,"maxChangedPixels":1,"maxChangedRatio":0.1});
        tolerant["reviewReason"] = json!("reviewed variation");
        parse(&tolerant).unwrap();
        for bad in [json!(-0.1), json!(1.1), Value::Null] {
            let mut v = tolerant.clone(); v["thresholds"]["maxChangedRatio"] = bad; assert!(parse(&v).is_err());
        }
        let mut exact_with_t = input(); exact_with_t["thresholds"] = json!({"channel":0,"maxChangedPixels":0,"maxChangedRatio":0});
        assert!(parse(&exact_with_t).is_err());

        // Subset & mask targets must be safe, unique, and match selected captures.
        let mut subset = input();
        subset["captureSet"] = json!({"mode":"subset","captures":[{"captureId":"shot","surface":"main"}],"reason":"review"});
        let policy = parse(&subset).unwrap();
        policy.validate_targets(&BTreeSet::from([key("shot")])).unwrap();
        assert!(policy.validate_targets(&BTreeSet::from([key("other")])).is_err());
        subset["captureSet"]["captures"] = json!([{"captureId":"../escape","surface":"main"}]);
        assert!(parse(&subset).is_err());

        let mask = json!({"captureId":"other","surface":"main","rect":{"x":0,"y":0,"width":1,"height":1},"reason":"clock"});
        let mut with_mask = input(); with_mask["masks"] = json!([mask.clone()]);
        assert!(parse(&with_mask).unwrap().validate_targets(&BTreeSet::from([key("shot")])).is_err());
        for bad_rect in [json!({"x":0,"y":0,"width":0,"height":1}), json!({"x":u32::MAX,"y":0,"width":2,"height":1})] {
            let mut bad = mask.clone(); bad["rect"] = bad_rect;
            with_mask["masks"] = json!([bad]); assert!(parse(&with_mask).is_err());
        }
        with_mask["masks"] = json!([mask.clone(), mask]); assert!(parse(&with_mask).is_err());
    }
}
