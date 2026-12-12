use std::slice;

use serde_json::Value;
use zgui::{
    view::{AttrName, CustomPropertyName},
    vocab::{AriaCurrent, HasPopup, Live, Orientation, SortDirection, Toggled, prop::drawing},
};

use super::{Port, Result, boolean, string};
use crate::{
    StyleDiagnostic,
    properties::{
        Mutation, NumericField, Relation, ScalarRelation, Style, StyleOwner, UNITLESS,
        normalize_name, parse_role,
    },
    registry::Handle,
};

impl Port {
    pub(super) fn property(&self, handle: Handle, name: &str, value: &Value) -> Result<()> {
        let bridge = &self.bridge;
        let (dom, native) = {
            let registry = bridge.registry.borrow();
            (registry.dom_handle(), registry.native(handle)?)
        };
        if name.starts_with("on") {
            return self.bind_event(handle, name, value);
        }
        if name == "class" || name == "__zguiClass" {
            bridge.properties.borrow_mut().set_class_text(
                handle.token(),
                name != "class",
                opt_str(value)?,
            );
            return Ok(());
        }
        if name == "testId" {
            let id = opt_str(value)?;
            if id.is_some_and(|s| s.len() > 512) {
                return Err("testId exceeds 512 UTF-8 bytes".into());
            }
            bridge
                .registry
                .borrow_mut()
                .set_test_id(handle, id.map(str::to_owned))?;
            return Ok(());
        }
        if name == "data-zgui-source" {
            let source = opt_str(value)?;
            dom.set_attribute(native, AttrName::new("data-zgui-source"), source);
            bridge
                .registry
                .borrow_mut()
                .record_dev_source(handle.token(), source.map(str::to_owned));
            return Ok(());
        }
        let style_owner = match name {
            "style" => Some(StyleOwner::Application),
            "__zguiStyle" => Some(StyleOwner::Defaults),
            "__zguiInvariantStyle" => Some(StyleOwner::Invariants),
            _ => None,
        };
        let mutation = if let Some(owner) = style_owner {
            match style(owner, value) {
                Ok(s) => Mutation::Style(owner, s),
                Err(diagnostic) => return self.style_error(diagnostic),
            }
        } else if CustomPropertyName::parse(name).is_some() {
            match css_value(name, value) {
                Ok(v) => Mutation::Custom(name.into(), v),
                Err(diagnostic) => return self.style_error(diagnostic),
            }
        } else if let Some(relation) = ScalarRelation::parse(name) {
            let registry = bridge.registry.borrow();
            if registry.is_text(handle)? {
                return Err(format!("{name} cannot be set on a raw text node").into());
            }
            let target = if value.is_null() {
                None
            } else {
                let target = self.handle(value)?;
                if registry.is_text(target)? {
                    return Err(format!("{name} target cannot be a raw text node").into());
                }
                Some(zgui::vocab::NodeId(registry.native(target)?.as_u64()))
            };
            Mutation::ScalarRelation(relation, target)
        } else if let Some(relation) = Relation::parse(name) {
            let targets: &[Value] = match value {
                Value::Null => &[],
                Value::Array(_) if matches!(relation, Relation::PopupFor) => {
                    return Err("ariaPopupFor requires a single native node".into());
                }
                Value::Array(nodes) => nodes,
                single => slice::from_ref(single),
            };
            let registry = bridge.registry.borrow();
            if targets.len() > registry.node_limit() {
                return Err("accessibility relations exceed the session node limit".into());
            }
            let nodes = targets
                .iter()
                .map(|v| {
                    Ok(zgui::vocab::NodeId(
                        registry.native(self.handle(v)?)?.as_u64(),
                    ))
                })
                .collect::<Result<Vec<_>>>()?;
            Mutation::Relation(relation, nodes)
        } else {
            scalar(name, value)?
        };
        {
            let registry = bridge.registry.borrow();
            match &mutation {
                Mutation::Attribute("src", value) => {
                    if value.is_some() {
                        self.creating()?;
                    }
                    registry.require_image(handle)?;
                }
                Mutation::Attribute("secure", _) => registry.require_field(handle)?,
                Mutation::Drawing(_, _) => registry.require_vector(handle)?,
                m if m.requires_editable() => registry.require_editable(handle)?,
                _ => (),
            }
        }
        let result = bridge
            .properties
            .borrow_mut()
            .apply(&dom, native, handle.token(), mutation);
        match result {
            Ok(Some(value)) => {
                bridge.host.set_value(native, &value);
                Ok(())
            }
            Ok(None) => Ok(()),
            Err(diagnostic) => self.style_error(diagnostic),
        }
    }

    fn style_error(&self, diagnostic: StyleDiagnostic) -> Result<()> {
        let message = self
            .bridge
            .options
            .strict_styles
            .then(|| format!("{}: {}", diagnostic.code, diagnostic.message));
        self.bridge.style_diagnostics.borrow_mut().push(diagnostic);
        match message {
            Some(message) => Err(message.into()),
            None => Ok(()),
        }
    }
}

fn opt_str(v: &Value) -> Result<Option<&str>> {
    if v.is_null() {
        Ok(None)
    } else {
        string(v).map(Some)
    }
}

fn diagnostic(message: impl Into<String>) -> StyleDiagnostic {
    StyleDiagnostic {
        code: "STYLE_VALUE_INVALID",
        message: message.into(),
    }
}

fn css_value(name: &str, v: &Value) -> Result<Option<String>, StyleDiagnostic> {
    match v {
        Value::Null => Ok(None),
        Value::String(text) => Ok(Some(text.clone())),
        Value::Number(number) => number
            .as_f64()
            .filter(|n| n.is_finite() && (name.starts_with("--") || UNITLESS.contains(&name)))
            .map(|n| Some(n.to_string()))
            .ok_or_else(|| {
                diagnostic(format!(
                    "STYLE_VALUE_INVALID: numeric {name} requires a finite custom or unitless value"
                ))
            }),
        _ => Err(diagnostic(
            "STYLE_VALUE_INVALID: expected string, unitless number, or null",
        )),
    }
}

fn style(owner: StyleOwner, v: &Value) -> Result<Style, StyleDiagnostic> {
    match v {
        Value::Null => Ok(Style::Empty),
        Value::String(s) if matches!(owner, StyleOwner::Application) => Ok(Style::Text(s.clone())),
        Value::String(_) => Err(diagnostic(
            "STYLE_VALUE_INVALID: SDK ownership requires a declaration map",
        )),
        // JS sends Object.entries, not a JSON object: CSS shorthand order is observable.
        Value::Array(pairs) => {
            let entries = pairs
                .iter()
                .map(|p| {
                    let Some([Value::String(key), value]) = p.as_array().map(Vec::as_slice) else {
                        return Err(diagnostic(
                            "STYLE_VALUE_INVALID: expected ordered style entries",
                        ));
                    };
                    let key = normalize_name(key.clone())?;
                    let value = css_value(&key, value)?;
                    Ok((key, value))
                })
                .collect::<Result<Vec<_>, _>>()?;
            Ok(Style::Object(entries))
        }
        _ => Err(diagnostic(
            "STYLE_VALUE_INVALID: style must be a CSS string or declaration map",
        )),
    }
}

fn scalar(name: &str, v: &Value) -> Result<Mutation> {
    let text = || opt_str(v).map(|s| s.map(str::to_owned));
    let opt_bool = || {
        if v.is_null() {
            Ok(None)
        } else {
            boolean(v).map(Some)
        }
    };
    let flag = || opt_bool().map(Option::unwrap_or_default);
    Ok(match name {
        "id" => Mutation::Attribute("id", text()?),
        "src" => {
            let s = opt_str(v)?;
            if s.is_some_and(|s| s.len() > 4096) {
                return Err("src exceeds 4096 UTF-8 bytes".into());
            }
            Mutation::Attribute("src", s.map(str::to_owned))
        }
        "title" => Mutation::Attribute("title", text()?),
        "tabIndex" => {
            let n = if v.is_null() {
                None
            } else {
                Some(
                    v.as_i64()
                        .and_then(|v| i32::try_from(v).ok())
                        .ok_or("tabIndex must be a signed 32-bit integer")?
                        .to_string(),
                )
            };
            Mutation::Attribute("tabindex", n)
        }
        "disabled" => Mutation::Disabled(flag()?),
        "inert" => Mutation::Inert(flag()?),
        "readOnly" => Mutation::ReadOnly(flag()?),
        "value" => Mutation::Value(text()?.unwrap_or_default()),
        "defaultValue" => Mutation::DefaultValue(text()?.unwrap_or_default()),
        "placeholder" => Mutation::Placeholder(text()?),
        "secure" => Mutation::Attribute("secure", flag()?.then(String::new)),
        "documentSelection" => Mutation::Attribute(
            "data-zgui-document-selection",
            flag()?.then(|| "true".into()),
        ),
        "role" => Mutation::Role(parse_role(opt_str(v)?).ok_or("unsupported accessibility role")?),
        "ariaLabel" => Mutation::Label(text()?),
        "ariaDescription" => Mutation::Description(text()?),
        "ariaKeyShortcuts" => Mutation::KeyShortcuts(text()?),
        "ariaBusy" => Mutation::Busy(flag()?),
        "ariaHidden" => Mutation::Hidden(flag()?),
        "ariaModal" => Mutation::Modal(flag()?),
        "open" => Mutation::Open(flag()?),
        "required" => Mutation::Required(flag()?),
        "invalid" => Mutation::Invalid(flag()?),
        "expanded" => Mutation::Expanded(opt_bool()?),
        "selected" => Mutation::Selected(opt_bool()?),
        "checked" => Mutation::Checked(if v.as_str() == Some("mixed") {
            Some(Toggled::Mixed)
        } else {
            opt_bool()?.map(Toggled::from)
        }),
        "ariaLevel" => Mutation::Level(if v.is_null() {
            None
        } else {
            let level = super::uint(v)?;
            if level == 0 {
                return Err("ariaLevel must be positive".into());
            }
            Some(level as usize)
        }),
        "ariaValueMin" | "ariaValueMax" | "ariaValueNow" | "ariaValueStep" => {
            let field = match name {
                "ariaValueMin" => NumericField::Min,
                "ariaValueMax" => NumericField::Max,
                "ariaValueNow" => NumericField::Value,
                _ => NumericField::Step,
            };
            let n = if v.is_null() {
                None
            } else {
                Some(
                    v.as_f64()
                        .filter(|n| n.is_finite())
                        .ok_or("expected a finite number")?,
                )
            };
            Mutation::Numeric(field, n)
        }
        "orientation" => Mutation::Orientation(match opt_str(v)? {
            None => None,
            Some("horizontal") => Some(Orientation::Horizontal),
            Some("vertical") => Some(Orientation::Vertical),
            _ => return Err("unsupported orientation".into()),
        }),
        "ariaLive" => Mutation::Live(match opt_str(v)? {
            None => None,
            Some("off") => Some(Live::Off),
            Some("polite") => Some(Live::Polite),
            Some("assertive") => Some(Live::Assertive),
            _ => return Err("unsupported ariaLive".into()),
        }),
        "ariaHasPopup" => Mutation::HasPopup(match opt_str(v)? {
            None => None,
            Some("menu") => Some(HasPopup::Menu),
            Some("listbox") => Some(HasPopup::Listbox),
            Some("tree") => Some(HasPopup::Tree),
            Some("grid") => Some(HasPopup::Grid),
            Some("dialog") => Some(HasPopup::Dialog),
            _ => return Err("unsupported ariaHasPopup".into()),
        }),
        "ariaSort" => Mutation::Sort(match opt_str(v)? {
            None | Some("none") => None,
            Some("ascending") => Some(SortDirection::Ascending),
            Some("descending") => Some(SortDirection::Descending),
            Some("other") => Some(SortDirection::Other),
            _ => return Err("unsupported ariaSort".into()),
        }),
        "ariaCurrent" => Mutation::Current(match opt_str(v)? {
            None => None,
            Some("false") => Some(AriaCurrent::False),
            Some("true") => Some(AriaCurrent::True),
            Some("page") => Some(AriaCurrent::Page),
            Some("step") => Some(AriaCurrent::Step),
            Some("location") => Some(AriaCurrent::Location),
            Some("date") => Some(AriaCurrent::Date),
            Some("time") => Some(AriaCurrent::Time),
            _ => return Err("unsupported ariaCurrent".into()),
        }),
        drawing::PATHS => Mutation::Drawing(drawing::PATHS, text()?),
        drawing::VIEW_BOX => Mutation::Drawing(drawing::VIEW_BOX, text()?),
        drawing::DOCUMENT => {
            let source = opt_str(v)?;
            if let Some(source) = source {
                zgui_static_core::validate_drawing(source)?;
            }
            Mutation::Drawing(drawing::DOCUMENT, source.map(str::to_owned))
        }
        data if data.starts_with("data-") => {
            let suffix = &data[5..];
            if suffix.is_empty()
                || !suffix.bytes().all(|b| {
                    b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_')
                })
            {
                return Err("unsupported data attribute name".into());
            }
            Mutation::DataAttribute(name.into(), text()?)
        }
        _ => return Err(format!("unsupported Ibex native property: {name}").into()),
    })
}
