//! Native property vocabulary. Null and undefined both clear a property's value.
//! Field/editor `value` loads through the native host, with empty values clearing
//! to empty text. `defaultValue` initializes only once and is ignored after any
//! explicit value assignment; only initialization metadata is retained here.
//!
//! Application classes and inline declarations are separate from SDK ownership.
//! All inline updates parse before committing through the native DOM transaction.

use crate::{
    StyleDiagnostic,
    js::{self, L, Object, S, Value},
};
use js_runtime::{
    JsResult, PendingException, v8,
    v8_helpers::{throw_range_error, throw_type_error},
};
use rustc_hash::{FxHashMap, FxHashSet};
use std::sync::Arc;
use zgui::vocab::prop::drawing;
use zgui::{
    view::{
        AttrName, ClassName, CustomPropertyName, DomHandle, NodeId, PropKey, PropValue, Semantics,
        UiState,
    },
    vocab::{
        AriaCurrent, HasPopup, Invalid, Live, Orientation, Role, SemanticFlags, SortDirection,
        Toggled,
    },
};

#[derive(Clone, Default, PartialEq)]
pub(crate) enum Style {
    #[default]
    Empty,
    Text(String),
    Object(Vec<(String, Option<String>)>),
}

impl Style {
    fn affects_font(&self) -> bool {
        match self {
            Self::Empty => false,
            Self::Text(_) => true,
            Self::Object(properties) => properties.iter().any(|(key, value)| {
                value.is_some()
                    && (key == "font-family"
                        || key == "font"
                        || key == "all"
                        || key.starts_with("--"))
            }),
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) enum StyleOwner {
    Application,
    Defaults,
    Invariants,
}

#[derive(Clone)]
pub(crate) enum Mutation {
    Class(&'static str, Option<Arc<str>>),
    TestId(Option<String>),
    Style(StyleOwner, Style),
    Attribute(&'static str, Option<String>),
    Disabled(bool),
    Inert(bool),
    ReadOnly(bool),
    Value(String),
    DefaultValue(String),
    Placeholder(Option<String>),
    Role(Role),
    Label(Option<String>),
    Description(Option<String>),
    Sort(Option<SortDirection>),
    Current(Option<AriaCurrent>),
    KeyShortcuts(Option<String>),
    Custom(String, Option<String>),
    DataAttribute(String, Option<String>),
    Drawing(&'static str, Option<String>),
    Checked(Option<Toggled>),
    Expanded(Option<bool>),
    Selected(Option<bool>),
    Open(bool),
    Invalid(bool),
    Required(bool),
    Hidden(bool),
    Modal(bool),
    HasPopup(Option<HasPopup>),
    Orientation(Option<Orientation>),
    Level(Option<usize>),
    Busy(bool),
    Live(Option<Live>),
    Numeric(NumericField, Option<f64>),
    Relation(Relation, Vec<zgui::vocab::NodeId>),
    ScalarRelation(ScalarRelation, Option<zgui::vocab::NodeId>),
}

#[derive(Clone, Copy)]
pub(crate) enum NumericField {
    Min,
    Max,
    Value,
    Step,
}

#[derive(Clone, Copy)]
pub(crate) enum Relation {
    LabelledBy,
    DescribedBy,
    Controls,
    Owns,
    RadioGroup,
    PopupFor,
}

#[derive(Clone, Copy)]
pub(crate) enum ScalarRelation {
    ActiveDescendant,
}

impl ScalarRelation {
    pub(crate) fn parse(name: &str) -> Option<Self> {
        match name {
            "ariaActiveDescendant" => Some(Self::ActiveDescendant),
            _ => None,
        }
    }
}

impl Relation {
    pub(crate) fn parse(name: &str) -> Option<Self> {
        Some(match name {
            "ariaLabelledBy" => Self::LabelledBy,
            "ariaDescribedBy" => Self::DescribedBy,
            "ariaControls" => Self::Controls,
            "ariaOwns" => Self::Owns,
            "ariaRadioGroup" => Self::RadioGroup,
            "ariaPopupFor" => Self::PopupFor,
            _ => return None,
        })
    }
}

fn numeric<'js>(ctx: &mut S<'js, '_>, value: Value<'js>) -> JsResult<Option<f64>> {
    if value.is_null() || value.is_undefined() {
        return Ok(None);
    }
    let number = js::as_number(value)
        .ok_or_else(|| throw_type_error(ctx, "aria value properties must be finite numbers"))?;
    if !number.is_finite() {
        return Err(throw_type_error(
            ctx,
            "aria value properties must be finite numbers",
        ));
    }
    Ok(Some(number))
}

fn validate_svg(ctx: &mut S<'_, '_>, source: &str) -> JsResult<()> {
    zgui_static_core::validate_drawing(source)
        .map_err(|error| throw_type_error(ctx, &error.to_string()))
}

impl Mutation {
    // Keep native validation separate from exceptions from user getters and proxies.
    pub(crate) fn parse<'js>(
        ctx: &mut S<'js, '_>,
        name: &str,
        value: Value<'js>,
    ) -> JsResult<Result<Self, StyleDiagnostic>> {
        let owner = match name {
            "style" => StyleOwner::Application,
            "__zguiStyle" => StyleOwner::Defaults,
            "__zguiInvariantStyle" => StyleOwner::Invariants,
            custom if CustomPropertyName::parse(custom).is_some() => {
                return Ok(
                    style_value(ctx, custom, value).map(|v| Self::Custom(custom.to_owned(), v))
                );
            }
            _ => return Self::parse_value(ctx, name, value).map(Ok),
        };
        if value.is_null_or_undefined() {
            return Ok(Ok(Self::Style(owner, Style::Empty)));
        }
        if let Ok(text) = L::<v8::String>::try_from(value) {
            return if matches!(owner, StyleOwner::Application) {
                Ok(Ok(Self::Style(
                    owner,
                    Style::Text(text.to_rust_string_lossy(ctx)),
                )))
            } else {
                Ok(Err(style_diagnostic(
                    "STYLE_VALUE_INVALID: SDK ownership requires a declaration map",
                )))
            };
        }
        let Ok(object) = Object::try_from(value) else {
            return Ok(Err(style_diagnostic(
                "STYLE_VALUE_INVALID: style must be a CSS string or object",
            )));
        };
        if value.is_array() || value.is_function() {
            return Ok(Err(style_diagnostic(
                "STYLE_VALUE_INVALID: style must be a CSS string or object",
            )));
        }
        let keys = js::own_enumerable_keys(ctx, object)?;
        let mut properties = Vec::with_capacity(keys.length() as usize);
        for i in 0..keys.length() {
            let key = js::index(ctx, keys, i)?;
            let value = object.get(ctx, key).ok_or(PendingException)?;
            let key = js::string(ctx, key, "expected a style property name")?;
            let key = match normalize_name(key) {
                Ok(key) => key,
                Err(error) => return Ok(Err(error)),
            };
            let value = match style_value(ctx, &key, value) {
                Ok(value) => value,
                Err(error) => return Ok(Err(error)),
            };
            properties.push((key, value));
        }
        Ok(Ok(Self::Style(owner, Style::Object(properties))))
    }

    fn parse_value<'js>(ctx: &mut S<'js, '_>, name: &str, value: Value<'js>) -> JsResult<Self> {
        let empty = value.is_null() || value.is_undefined();
        let mut string = |value| {
            js::optional(ctx, value, |ctx, value| {
                js::string(ctx, value, "expected a string")
            })
        };
        match name {
            "class" => Ok(Self::Class("class", string(value)?.map(Arc::<str>::from))),
            "__zguiClass" => Ok(Self::Class(
                "__zguiClass",
                string(value)?.map(Arc::<str>::from),
            )),
            "testId" => {
                let value = string(value)?;
                if value.as_ref().is_some_and(|value| value.len() > 512) {
                    return Err(throw_type_error(ctx, "testId exceeds 512 UTF-8 bytes"));
                }
                Ok(Self::TestId(value))
            }
            "id" => Ok(Self::Attribute("id", string(value)?)),
            "src" => {
                let source = string(value)?;
                if source.as_ref().is_some_and(|source| source.len() > 4096) {
                    return Err(throw_type_error(ctx, "src exceeds 4096 UTF-8 bytes"));
                }
                Ok(Self::Attribute("src", source))
            }
            "title" => Ok(Self::Attribute("title", string(value)?)),
            "tabIndex" if empty => Ok(Self::Attribute("tabindex", None)),
            "tabIndex" => {
                let number = js::as_number(value)
                    .ok_or_else(|| throw_type_error(ctx, "tabIndex must be an integer"))?;
                if !number.is_finite()
                    || number.fract() != 0.0
                    || number < i32::MIN as f64
                    || number > i32::MAX as f64
                {
                    return Err(throw_type_error(
                        ctx,
                        "tabIndex is outside the integer range",
                    ));
                }
                Ok(Self::Attribute(
                    "tabindex",
                    Some((number as i32).to_string()),
                ))
            }
            "disabled" => Ok(Self::Disabled(if empty {
                false
            } else {
                js::bool(ctx, value)?
            })),
            "inert" => Ok(Self::Inert(if empty {
                false
            } else {
                js::bool(ctx, value)?
            })),
            "readOnly" => Ok(Self::ReadOnly(if empty {
                false
            } else {
                js::bool(ctx, value)?
            })),
            "value" => Ok(Self::Value(string(value)?.unwrap_or_default())),
            "defaultValue" => Ok(Self::DefaultValue(string(value)?.unwrap_or_default())),
            "placeholder" => Ok(Self::Placeholder(string(value)?)),
            "secure" => Ok(Self::Attribute(
                "secure",
                if !empty && js::bool(ctx, value)? {
                    Some(String::new())
                } else {
                    None
                },
            )),
            "documentSelection" => Ok(Self::Attribute(
                "data-zgui-document-selection",
                if !empty && js::bool(ctx, value)? {
                    Some("true".to_owned())
                } else {
                    None
                },
            )),
            "ariaBusy" => Ok(Self::Busy(if empty {
                false
            } else {
                js::bool(ctx, value)?
            })),
            "ariaLive" => {
                let live = match string(value)?.as_deref() {
                    None => None,
                    Some("off") => Some(Live::Off),
                    Some("polite") => Some(Live::Polite),
                    Some("assertive") => Some(Live::Assertive),
                    Some(_) => return Err(throw_type_error(ctx, "unsupported aria-live value")),
                };
                Ok(Self::Live(live))
            }
            "ariaValueMin" => Ok(Self::Numeric(NumericField::Min, numeric(ctx, value)?)),
            "ariaValueMax" => Ok(Self::Numeric(NumericField::Max, numeric(ctx, value)?)),
            "ariaValueNow" => Ok(Self::Numeric(NumericField::Value, numeric(ctx, value)?)),
            "ariaValueStep" => Ok(Self::Numeric(NumericField::Step, numeric(ctx, value)?)),
            "checked" => {
                let toggled = if empty {
                    None
                } else if value.is_boolean() {
                    Some(Toggled::from(js::bool(ctx, value)?))
                } else if string(value)?.as_deref() == Some("mixed") {
                    Some(Toggled::Mixed)
                } else {
                    return Err(throw_type_error(
                        ctx,
                        "checked must be a boolean, \"mixed\", null, or undefined",
                    ));
                };
                Ok(Self::Checked(toggled))
            }
            "expanded" => Ok(Self::Expanded(js::optional(ctx, value, js::bool)?)),
            "selected" => Ok(Self::Selected(js::optional(ctx, value, js::bool)?)),
            "open" => Ok(Self::Open(if empty {
                false
            } else {
                js::bool(ctx, value)?
            })),
            "invalid" => Ok(Self::Invalid(if empty {
                false
            } else {
                js::bool(ctx, value)?
            })),
            "required" => Ok(Self::Required(if empty {
                false
            } else {
                js::bool(ctx, value)?
            })),
            "ariaHidden" => Ok(Self::Hidden(if empty {
                false
            } else {
                js::bool(ctx, value)?
            })),
            "ariaModal" => Ok(Self::Modal(if empty {
                false
            } else {
                js::bool(ctx, value)?
            })),
            "ariaHasPopup" => {
                let popup = match string(value)?.as_deref() {
                    None => None,
                    Some("menu") => Some(HasPopup::Menu),
                    Some("listbox") => Some(HasPopup::Listbox),
                    Some("tree") => Some(HasPopup::Tree),
                    Some("grid") => Some(HasPopup::Grid),
                    Some("dialog") => Some(HasPopup::Dialog),
                    Some(_) => return Err(throw_type_error(ctx, "unsupported ariaHasPopup value")),
                };
                Ok(Self::HasPopup(popup))
            }
            "ariaLevel" if empty => Ok(Self::Level(None)),
            "ariaLevel" => {
                let level = js::as_number(value)
                    .ok_or_else(|| throw_type_error(ctx, "ariaLevel must be a number"))?;
                if !level.is_finite()
                    || level.fract() != 0.0
                    || level < 1.0
                    || level > u32::MAX as f64
                {
                    return Err(throw_range_error(
                        ctx,
                        "ariaLevel must be an integer between 1 and 4294967295",
                    ));
                }
                Ok(Self::Level(Some(level as usize)))
            }
            "orientation" => {
                let orientation = match string(value)?.as_deref() {
                    None => None,
                    Some("horizontal") => Some(Orientation::Horizontal),
                    Some("vertical") => Some(Orientation::Vertical),
                    Some(_) => return Err(throw_type_error(ctx, "unsupported orientation")),
                };
                Ok(Self::Orientation(orientation))
            }
            drawing::PATHS => Ok(Self::Drawing(drawing::PATHS, string(value)?)),
            drawing::VIEW_BOX => Ok(Self::Drawing(drawing::VIEW_BOX, string(value)?)),
            drawing::DOCUMENT => {
                let source = string(value)?;
                if let Some(source) = &source {
                    validate_svg(ctx, source)?;
                }
                Ok(Self::Drawing(drawing::DOCUMENT, source))
            }
            "ariaLabel" => Ok(Self::Label(string(value)?)),
            "ariaDescription" => Ok(Self::Description(string(value)?)),
            "ariaSort" => Ok(Self::Sort(match string(value)?.as_deref() {
                None | Some("none") => None,
                Some("ascending") => Some(SortDirection::Ascending),
                Some("descending") => Some(SortDirection::Descending),
                Some("other") => Some(SortDirection::Other),
                Some(_) => return Err(throw_type_error(ctx, "unsupported ariaSort value")),
            })),
            "ariaCurrent" => Ok(Self::Current(match string(value)?.as_deref() {
                None => None,
                Some("false") => Some(AriaCurrent::False),
                Some("true") => Some(AriaCurrent::True),
                Some("page") => Some(AriaCurrent::Page),
                Some("step") => Some(AriaCurrent::Step),
                Some("location") => Some(AriaCurrent::Location),
                Some("date") => Some(AriaCurrent::Date),
                Some("time") => Some(AriaCurrent::Time),
                Some(_) => return Err(throw_type_error(ctx, "unsupported ariaCurrent value")),
            })),
            "ariaKeyShortcuts" => Ok(Self::KeyShortcuts(string(value)?)),
            "role" => {
                let role = match string(value)?.as_deref() {
                    None => Role::GenericContainer,
                    Some("alert") => Role::Alert,
                    Some("alertDialog") => Role::AlertDialog,
                    Some("button") => Role::Button,
                    Some("caption") => Role::Caption,
                    Some("cell") => Role::Cell,
                    Some("checkBox") => Role::CheckBox,
                    Some("columnHeader") => Role::ColumnHeader,
                    Some("comboBox") => Role::ComboBox,
                    Some("complementary") => Role::Complementary,
                    Some("dialog") => Role::Dialog,
                    Some("figure") => Role::Figure,
                    Some("form") => Role::Form,
                    Some("genericContainer") => Role::GenericContainer,
                    Some("grid") => Role::Grid,
                    Some("gridCell") => Role::GridCell,
                    Some("group") => Role::Group,
                    Some("heading") => Role::Heading,
                    Some("image") => Role::Image,
                    Some("label") => Role::Label,
                    Some("link") => Role::Link,
                    Some("list") => Role::List,
                    Some("listBox") => Role::ListBox,
                    Some("listBoxOption") => Role::ListBoxOption,
                    Some("listItem") => Role::ListItem,
                    Some("main") => Role::Main,
                    Some("menu") => Role::Menu,
                    Some("menuBar") => Role::MenuBar,
                    Some("menuItem") => Role::MenuItem,
                    Some("menuItemCheckBox") => Role::MenuItemCheckBox,
                    Some("menuItemRadio") => Role::MenuItemRadio,
                    Some("multilineTextInput") => Role::MultilineTextInput,
                    Some("navigation") => Role::Navigation,
                    Some("passwordInput") => Role::PasswordInput,
                    Some("progressIndicator") => Role::ProgressIndicator,
                    Some("radioButton") => Role::RadioButton,
                    Some("radioGroup") => Role::RadioGroup,
                    Some("region") => Role::Region,
                    Some("row") => Role::Row,
                    Some("rowGroup") => Role::RowGroup,
                    Some("rowHeader") => Role::RowHeader,
                    Some("scrollBar") => Role::ScrollBar,
                    Some("scrollView") => Role::ScrollView,
                    Some("slider") => Role::Slider,
                    Some("splitter") => Role::Splitter,
                    Some("status") => Role::Status,
                    Some("switch") => Role::Switch,
                    Some("tab") => Role::Tab,
                    Some("tabList") => Role::TabList,
                    Some("tabPanel") => Role::TabPanel,
                    Some("table") => Role::Table,
                    Some("textInput") => Role::TextInput,
                    Some("toolbar") => Role::Toolbar,
                    Some("tooltip") => Role::Tooltip,
                    _ => return Err(throw_type_error(ctx, "unsupported accessibility role")),
                };
                Ok(Self::Role(role))
            }
            "data-zgui-source" => Ok(Self::Attribute("data-zgui-source", string(value)?)),
            data if data.starts_with("data-") => {
                let suffix = &data[5..];
                let valid = !suffix.is_empty()
                    && suffix.bytes().all(|byte| {
                        byte.is_ascii_lowercase()
                            || byte.is_ascii_digit()
                            || byte == b'-'
                            || byte == b'_'
                    });
                if !valid {
                    return Err(throw_type_error(ctx, "unsupported data attribute name"));
                }
                Ok(Self::DataAttribute(data.to_owned(), string(value)?))
            }
            _ => Err(throw_type_error(
                ctx,
                &format!("unsupported native property: {name}"),
            )),
        }
    }

    pub(crate) fn requires_editable(&self) -> bool {
        matches!(
            self,
            Self::Value(_) | Self::DefaultValue(_) | Self::ReadOnly(_) | Self::Placeholder(_)
        )
    }
}

struct ComplexClassState {
    canonical: Option<Arc<str>>,
    internal: Option<Arc<str>>,
    native: Option<Arc<str>>,
    queued: bool,
}

enum ClassState {
    /// Single channel committed to native DOM (`queued == false`).
    SyncedSingle { is_internal: bool, value: Arc<str> },
    /// Brand-new single channel not yet committed to native DOM (`native == None`, `queued == true`).
    FreshSingle { is_internal: bool, value: Arc<str> },
    /// Dual-channel or mutated from a previously committed value.
    Complex(Box<ComplexClassState>),
}

#[derive(Default)]
struct StyleState {
    application: Style,
    defaults: Style,
    invariants: Style,
    direct: Vec<(String, Option<String>)>,
}

impl StyleState {
    fn affects_font(&self) -> bool {
        self.application.affects_font()
            || self.defaults.affects_font()
            || self.invariants.affects_font()
            || !self.direct.is_empty()
    }
}

#[derive(Default)]
pub(crate) struct Properties {
    styles: FxHashMap<u64, StyleState>,
    classes: FxHashMap<u64, ClassState>,
    class_dirty: Vec<u64>,
    semantics: FxHashMap<u64, Semantics>,
    initialized_values: FxHashSet<u64>,
    secure_tokens: FxHashSet<u64>,
    inline_font_tokens: FxHashSet<u64>,
    font_style_revision: u64,
}
impl Properties {
    pub(crate) fn remove(&mut self, token: u64) {
        self.styles.remove(&token);
        self.classes.remove(&token);
        self.semantics.remove(&token);
        self.initialized_values.remove(&token);
        self.secure_tokens.remove(&token);
        if self.inline_font_tokens.remove(&token) {
            self.font_style_revision = self.font_style_revision.wrapping_add(1);
        }
    }
    pub(crate) fn clear(&mut self) {
        self.styles.clear();
        self.classes.clear();
        self.class_dirty.clear();
        self.semantics.clear();
        self.initialized_values.clear();
        self.secure_tokens.clear();
        if !self.inline_font_tokens.is_empty() {
            self.inline_font_tokens.clear();
            self.font_style_revision = self.font_style_revision.wrapping_add(1);
        }
    }

    pub(crate) fn has_dirty_classes(&self) -> bool {
        !self.class_dirty.is_empty()
    }

    pub(crate) fn font_style_revision(&self) -> u64 {
        self.font_style_revision
    }

    pub(crate) fn inline_font_style_count(&self) -> usize {
        self.inline_font_tokens.len()
    }

    pub(crate) fn is_secure_token(&self, token: u64) -> bool {
        self.secure_tokens.contains(&token)
            || self
                .semantics
                .get(&token)
                .is_some_and(|sem| sem.role == Role::PasswordInput)
    }

    pub(crate) fn set_class_text(&mut self, token: u64, is_internal: bool, raw: Option<&str>) {
        self.set_class(token, is_internal, raw);
    }

    fn set_class<T: AsRef<str> + Into<Arc<str>>>(
        &mut self,
        token: u64,
        is_internal: bool,
        raw: Option<T>,
    ) {
        use std::collections::hash_map::Entry;
        let value = raw.filter(|v| !v.as_ref().trim().is_empty());
        match self.classes.entry(token) {
            Entry::Vacant(slot) => {
                if let Some(value) = value {
                    slot.insert(ClassState::FreshSingle {
                        is_internal,
                        value: value.into(),
                    });
                    self.class_dirty.push(token);
                }
            }
            Entry::Occupied(mut slot) => match slot.get_mut() {
                ClassState::SyncedSingle {
                    is_internal: cur_internal,
                    value: cur_value,
                } => {
                    if *cur_internal == is_internal {
                        if value.as_ref().map(AsRef::as_ref) == Some(cur_value.as_ref()) {
                            return;
                        }
                        let prev = Arc::clone(cur_value);
                        let value = value.map(Into::into);
                        let (canonical, internal) = if is_internal {
                            (None, value)
                        } else {
                            (value, None)
                        };
                        *slot.get_mut() = ClassState::Complex(Box::new(ComplexClassState {
                            canonical,
                            internal,
                            native: Some(prev),
                            queued: true,
                        }));
                        self.class_dirty.push(token);
                    } else if let Some(other) = value {
                        let prev = Arc::clone(cur_value);
                        let other = other.into();
                        let (canonical, internal) = if is_internal {
                            (Some(Arc::clone(&prev)), Some(other))
                        } else {
                            (Some(other), Some(Arc::clone(&prev)))
                        };
                        *slot.get_mut() = ClassState::Complex(Box::new(ComplexClassState {
                            canonical,
                            internal,
                            native: Some(prev),
                            queued: true,
                        }));
                        self.class_dirty.push(token);
                    }
                }
                ClassState::FreshSingle {
                    is_internal: cur_internal,
                    value: cur_value,
                } => {
                    if *cur_internal == is_internal {
                        if let Some(next) = value {
                            if next.as_ref() != cur_value.as_ref() {
                                *cur_value = next.into();
                            }
                        } else {
                            slot.remove();
                        }
                    } else if let Some(other) = value {
                        let existing = Arc::clone(cur_value);
                        let other = other.into();
                        let (canonical, internal) = if is_internal {
                            (Some(existing), Some(other))
                        } else {
                            (Some(other), Some(existing))
                        };
                        *slot.get_mut() = ClassState::Complex(Box::new(ComplexClassState {
                            canonical,
                            internal,
                            native: None,
                            queued: true,
                        }));
                    }
                }
                ClassState::Complex(complex) => {
                    let value = value.map(Into::into);
                    if is_internal {
                        complex.internal = value;
                    } else {
                        complex.canonical = value;
                    }
                    if !complex.queued {
                        complex.queued = true;
                        self.class_dirty.push(token);
                    }
                }
            },
        }
    }

    fn record_font_style_change(&mut self, token: u64, now_affects: bool) {
        let was_affecting = self.inline_font_tokens.contains(&token);
        if now_affects {
            self.inline_font_tokens.insert(token);
            self.font_style_revision = self.font_style_revision.wrapping_add(1);
        } else if was_affecting {
            self.inline_font_tokens.remove(&token);
            self.font_style_revision = self.font_style_revision.wrapping_add(1);
        }
    }

    pub(crate) fn apply_compiled(
        &mut self,
        dom: &DomHandle,
        node: NodeId,
        token: u64,
        mutation: &Mutation,
    ) -> Result<Option<String>, StyleDiagnostic> {
        if let Mutation::Class(name, value) = mutation {
            self.set_class(token, *name != "class", value.as_ref().map(Arc::clone));
            Ok(None)
        } else {
            self.apply(dom, node, token, mutation.clone())
        }
    }

    /// Returns an owned native value command, to execute after releasing this borrow.
    /// Only initialization metadata is retained; the native editor owns the text.
    pub(crate) fn apply(
        &mut self,
        dom: &DomHandle,
        node: NodeId,
        token: u64,
        mutation: Mutation,
    ) -> Result<Option<String>, StyleDiagnostic> {
        match mutation {
            Mutation::Value(value) => {
                self.initialized_values.insert(token);
                return Ok(Some(value));
            }
            Mutation::DefaultValue(value) => {
                return Ok(self.initialized_values.insert(token).then_some(value));
            }
            Mutation::Class(name, value) => {
                self.set_class(token, name != "class", value);
            }
            Mutation::Attribute(name, value) => {
                if name == "secure" {
                    if value.is_some() {
                        self.secure_tokens.insert(token);
                    } else {
                        self.secure_tokens.remove(&token);
                    }
                }
                dom.set_attribute(node, AttrName::new(name), value.as_deref());
            }
            Mutation::DataAttribute(name, value) => {
                dom.set_attribute(node, AttrName::new(&name), value.as_deref())
            }
            Mutation::Drawing(name, value) => dom.set_property(
                node,
                PropKey::new(name),
                value.as_deref().map_or(PropValue::Unset, PropValue::from),
            ),
            Mutation::Inert(inert) => dom.set_ui_state(node, UiState::INERT, inert),
            Mutation::Open(open) => dom.set_ui_state(node, UiState::OPEN, open),
            Mutation::Custom(name, value) => {
                let state = self.styles.entry(token).or_default();
                let direct = state
                    .direct
                    .iter()
                    .filter(|(key, _)| key != &name)
                    .map(|(key, value)| (key.as_str(), value.as_deref()))
                    .chain(std::iter::once((name.as_str(), value.as_deref())));
                commit_style(
                    dom,
                    node,
                    &state.defaults,
                    &state.application,
                    direct,
                    &state.invariants,
                )?;
                state.direct.retain(|(key, _)| key != &name);
                if value.is_some() {
                    state.direct.push((name, value));
                }
                let affects = state.affects_font();
                self.record_font_style_change(token, affects);
            }
            Mutation::Style(owner, next) => {
                let state = self.styles.entry(token).or_default();
                let (defaults, application, direct, invariants) = match owner {
                    StyleOwner::Application => (&state.defaults, &next, &[][..], &state.invariants),
                    StyleOwner::Defaults => (
                        &next,
                        &state.application,
                        state.direct.as_slice(),
                        &state.invariants,
                    ),
                    StyleOwner::Invariants => (
                        &state.defaults,
                        &state.application,
                        state.direct.as_slice(),
                        &next,
                    ),
                };
                // Equality skips native work, except direct application writes invalidate it.
                let unchanged = match owner {
                    StyleOwner::Application => state.application == next && state.direct.is_empty(),
                    StyleOwner::Defaults => state.defaults == next,
                    StyleOwner::Invariants => state.invariants == next,
                };
                if !unchanged {
                    commit_style(
                        dom,
                        node,
                        defaults,
                        application,
                        direct
                            .iter()
                            .map(|(key, value)| (key.as_str(), value.as_deref())),
                        invariants,
                    )?;
                }
                match owner {
                    StyleOwner::Application => {
                        state.application = next;
                        state.direct.clear();
                    }
                    StyleOwner::Defaults => state.defaults = next,
                    StyleOwner::Invariants => state.invariants = next,
                }
                if !unchanged {
                    let affects = state.affects_font();
                    self.record_font_style_change(token, affects);
                }
            }
            semantic => {
                let semantics = self.semantics.entry(token).or_default();
                match semantic {
                    Mutation::Disabled(disabled) => {
                        dom.set_ui_state(node, UiState::DISABLED, disabled);
                        if disabled {
                            semantics.flags |= SemanticFlags::DISABLED;
                        } else {
                            semantics.flags = semantics.flags & !SemanticFlags::DISABLED;
                        }
                    }
                    Mutation::ReadOnly(read_only) => {
                        dom.set_ui_state(node, UiState::READ_ONLY, read_only);
                        if read_only {
                            semantics.flags |= SemanticFlags::READ_ONLY;
                        } else {
                            semantics.flags = semantics.flags & !SemanticFlags::READ_ONLY;
                        }
                    }
                    Mutation::Checked(toggled) => {
                        dom.set_ui_state(node, UiState::CHECKED, toggled == Some(Toggled::True));
                        dom.set_ui_state(
                            node,
                            UiState::INDETERMINATE,
                            toggled == Some(Toggled::Mixed),
                        );
                        semantics.toggled = toggled;
                    }
                    Mutation::Expanded(expanded) => semantics.expanded = expanded,
                    Mutation::Selected(selected) => semantics.selected = selected,
                    Mutation::Invalid(invalid) => {
                        dom.set_ui_state(node, UiState::INVALID, invalid);
                        semantics.invalid = invalid.then_some(Invalid::True);
                    }
                    Mutation::Required(required) => {
                        dom.set_ui_state(node, UiState::REQUIRED, required);
                        if required {
                            semantics.flags |= SemanticFlags::REQUIRED;
                        } else {
                            semantics.flags = semantics.flags & !SemanticFlags::REQUIRED;
                        }
                    }
                    Mutation::Hidden(hidden) => {
                        if hidden {
                            semantics.flags |= SemanticFlags::HIDDEN;
                        } else {
                            semantics.flags = semantics.flags & !SemanticFlags::HIDDEN;
                        }
                    }
                    Mutation::Modal(modal) => {
                        if modal {
                            semantics.flags |= SemanticFlags::MODAL;
                        } else {
                            semantics.flags = semantics.flags & !SemanticFlags::MODAL;
                        }
                    }
                    Mutation::HasPopup(popup) => semantics.has_popup = popup,
                    Mutation::Orientation(orientation) => semantics.orientation = orientation,
                    Mutation::Placeholder(placeholder) => {
                        semantics.placeholder = placeholder.map(Into::into)
                    }
                    Mutation::Busy(busy) => {
                        if busy {
                            semantics.flags |= SemanticFlags::BUSY;
                        } else {
                            semantics.flags = semantics.flags & !SemanticFlags::BUSY;
                        }
                    }
                    Mutation::Live(live) => semantics.live = live,
                    Mutation::Numeric(field, number) => match field {
                        NumericField::Min => semantics.numeric.min = number,
                        NumericField::Max => semantics.numeric.max = number,
                        NumericField::Value => semantics.numeric.value = number,
                        NumericField::Step => semantics.numeric.step = number,
                    },
                    Mutation::Relation(relation, targets) => match relation {
                        Relation::LabelledBy => semantics.relations.labelled_by = targets,
                        Relation::DescribedBy => semantics.relations.described_by = targets,
                        Relation::Controls => semantics.relations.controls = targets,
                        Relation::Owns => semantics.relations.owns = targets,
                        Relation::RadioGroup => semantics.relations.radio_group = targets,
                        Relation::PopupFor => {
                            semantics.relations.popup_for = targets.first().copied()
                        }
                    },
                    Mutation::ScalarRelation(relation, target) => match relation {
                        ScalarRelation::ActiveDescendant => {
                            semantics.relations.active_descendant = target
                        }
                    },
                    Mutation::Role(role) => semantics.role = role,
                    Mutation::Level(level) => semantics.position.level = level,
                    Mutation::Label(label) => semantics.label = label.map(Into::into),
                    Mutation::Description(description) => {
                        semantics.description = description.map(Into::into)
                    }
                    Mutation::Sort(direction) => semantics.sort_direction = direction,
                    Mutation::Current(current) => semantics.current = current,
                    Mutation::KeyShortcuts(shortcuts) => {
                        semantics.keyboard_shortcut = shortcuts.map(Into::into)
                    }
                    _ => unreachable!(),
                }
                if *semantics == Semantics::default() {
                    dom.set_semantics(node, None);
                    self.semantics.remove(&token);
                } else {
                    dom.set_semantics(node, Some(semantics));
                }
            }
        }
        Ok(None)
    }
    pub(crate) fn finish_turn(&mut self, dom: &DomHandle, resolve: impl Fn(u64) -> Option<NodeId>) {
        use std::collections::hash_map::Entry;
        if self.class_dirty.is_empty() {
            return;
        }
        let mut dirty = std::mem::take(&mut self.class_dirty);
        let mut scratch = None;
        for token in dirty.drain(..) {
            let Some(native) = resolve(token) else {
                if let Some(ClassState::Complex(complex)) = self.classes.get_mut(&token) {
                    complex.queued = false;
                }
                continue;
            };
            let Entry::Occupied(mut entry) = self.classes.entry(token) else {
                continue;
            };
            match entry.get_mut() {
                ClassState::SyncedSingle { .. } => {}
                ClassState::FreshSingle { is_internal, value } => {
                    let is_internal = *is_internal;
                    // Fast path: single class token with no internal SDK class and no duplicate tokens.
                    let trimmed = value.trim_ascii();
                    if !trimmed.is_empty() && !trimmed.bytes().any(|b| b.is_ascii_whitespace()) {
                        let single = [ClassName::new(trimmed)];
                        dom.set_classes(native, &single);
                        let stored = if trimmed.len() == value.len() {
                            Arc::clone(value)
                        } else {
                            Arc::<str>::from(trimmed)
                        };
                        *entry.get_mut() = ClassState::SyncedSingle {
                            is_internal,
                            value: stored,
                        };
                        continue;
                    }
                    let (classes, fingerprint): &mut (Vec<ClassName>, String) =
                        scratch.get_or_insert_with(Default::default);
                    classes.clear();
                    fingerprint.clear();
                    for class in value.split_ascii_whitespace().map(ClassName::new) {
                        if !classes.contains(&class) {
                            if !fingerprint.is_empty() {
                                fingerprint.push(' ');
                            }
                            fingerprint.push_str(class.as_str());
                            classes.push(class);
                        }
                    }
                    if classes.is_empty() {
                        entry.remove();
                    } else {
                        dom.set_classes(native, classes);
                        let stored = if fingerprint.as_str() == value.as_ref() {
                            Arc::clone(value)
                        } else {
                            Arc::<str>::from(fingerprint.as_str())
                        };
                        *entry.get_mut() = ClassState::SyncedSingle {
                            is_internal,
                            value: stored,
                        };
                    }
                }
                ClassState::Complex(complex) => {
                    complex.queued = false;
                    let (classes, fingerprint) = scratch.get_or_insert_with(Default::default);
                    classes.clear();
                    fingerprint.clear();
                    for value in [complex.internal.as_deref(), complex.canonical.as_deref()]
                        .into_iter()
                        .flatten()
                    {
                        for class in value.split_ascii_whitespace().map(ClassName::new) {
                            if !classes.contains(&class) {
                                if !fingerprint.is_empty() {
                                    fingerprint.push(' ');
                                }
                                fingerprint.push_str(class.as_str());
                                classes.push(class);
                            }
                        }
                    }
                    let next_native = (!fingerprint.is_empty()).then_some(fingerprint.as_str());
                    if complex.native.as_deref() != next_native {
                        dom.set_classes(native, classes);
                        complex.native = next_native.map(Arc::<str>::from);
                    }
                    match (&complex.internal, &complex.canonical) {
                        (None, None) => {
                            entry.remove();
                        }
                        (None, Some(canonical)) => {
                            let synced = complex
                                .native
                                .clone()
                                .unwrap_or_else(|| Arc::clone(canonical));
                            *entry.get_mut() = ClassState::SyncedSingle {
                                is_internal: false,
                                value: synced,
                            };
                        }
                        (Some(internal), None) => {
                            let synced = complex
                                .native
                                .clone()
                                .unwrap_or_else(|| Arc::clone(internal));
                            *entry.get_mut() = ClassState::SyncedSingle {
                                is_internal: true,
                                value: synced,
                            };
                        }
                        (Some(_), Some(_)) => {}
                    }
                }
            }
        }
        self.class_dirty = dirty;
    }
}
fn commit_style<'a>(
    dom: &DomHandle,
    node: NodeId,
    defaults: &Style,
    application: &Style,
    direct: impl Iterator<Item = (&'a str, Option<&'a str>)>,
    invariants: &Style,
) -> Result<(), StyleDiagnostic> {
    use zgui::view::dom::InlineStyle;
    fn append<'a>(entries: &mut Vec<InlineStyle<'a>>, style: &'a Style, important: bool) {
        match style {
            Style::Empty => {}
            Style::Text(text) => entries.push(InlineStyle::Text(text)),
            Style::Object(properties) => {
                for (key, value) in properties {
                    if let Some(value) = value {
                        entries.push(InlineStyle::Declaration(key, value, important));
                    }
                }
            }
        }
    }
    zgui_profile::latency::mark("bridge.style");
    let count = |style: &Style| match style {
        Style::Empty => 0,
        Style::Text(_) => 1,
        Style::Object(properties) => properties.len(),
    };
    let mut entries = Vec::with_capacity(
        count(defaults)
            + count(application)
            + count(invariants)
            + direct.size_hint().1.unwrap_or(0),
    );
    append(&mut entries, defaults, false);
    append(&mut entries, application, false);
    for (key, value) in direct {
        if let Some(value) = value {
            entries.push(InlineStyle::Declaration(key, value, false));
        }
    }
    append(&mut entries, invariants, true);
    let result = dom.replace_inline_style(node, &entries);
    zgui_profile::latency::mark("bridge.style.done");
    result.map_err(|message| StyleDiagnostic {
        code: "STYLE_PARSE_INVALID",
        message,
    })
}

fn style_diagnostic(message: impl Into<String>) -> StyleDiagnostic {
    StyleDiagnostic {
        code: "STYLE_VALUE_INVALID",
        message: message.into(),
    }
}

fn normalize_name(key: String) -> Result<String, StyleDiagnostic> {
    if key.starts_with("--") {
        return if CustomPropertyName::parse(&key).is_some() {
            Ok(key)
        } else {
            Err(style_diagnostic(
                "STYLE_NAME_INVALID: invalid custom property",
            ))
        };
    }
    if let Some((_, native)) = CAMEL_PROPERTIES.iter().find(|(alias, _)| *alias == key) {
        return Ok((*native).into());
    }
    if !key.is_empty()
        && key
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte == b'-')
    {
        return Ok(key);
    }
    Err(style_diagnostic(format!(
        "STYLE_NAME_INVALID: unsupported native style name {key}"
    )))
}

fn style_value(
    ctx: &mut S<'_, '_>,
    key: &str,
    value: Value<'_>,
) -> Result<Option<String>, StyleDiagnostic> {
    if value.is_null() || value.is_undefined() {
        return Ok(None);
    }
    if let Some(number) = js::as_number(value) {
        if number.is_finite() && (key.starts_with("--") || UNITLESS.contains(&key)) {
            return Ok(Some(number.to_string()));
        }
        return Err(style_diagnostic(format!(
            "STYLE_VALUE_INVALID: numeric {key} requires a finite custom or unitless value"
        )));
    }
    let value = L::<v8::String>::try_from(value).map_err(|_| {
        style_diagnostic(
            "STYLE_VALUE_INVALID: style values must be strings, finite unitless numbers, or empty",
        )
    })?;
    Ok(Some(value.to_rust_string_lossy(ctx)))
}

const UNITLESS: &[&str] = &[
    "opacity",
    "flex",
    "flex-grow",
    "flex-shrink",
    "font-weight",
    "line-height",
    "z-index",
    "order",
    "animation-iteration-count",
    "scale",
];

const CAMEL_PROPERTIES: &[(&str, &str)] = &[
    ("boxSizing", "box-sizing"),
    ("flexDirection", "flex-direction"),
    ("flexWrap", "flex-wrap"),
    ("flexGrow", "flex-grow"),
    ("flexShrink", "flex-shrink"),
    ("flexBasis", "flex-basis"),
    ("alignItems", "align-items"),
    ("alignSelf", "align-self"),
    ("justifyContent", "justify-content"),
    ("justifySelf", "justify-self"),
    ("rowGap", "row-gap"),
    ("columnGap", "column-gap"),
    ("gridTemplateColumns", "grid-template-columns"),
    ("gridTemplateRows", "grid-template-rows"),
    ("gridColumn", "grid-column"),
    ("gridRow", "grid-row"),
    ("gridArea", "grid-area"),
    ("gridAutoFlow", "grid-auto-flow"),
    ("paddingTop", "padding-top"),
    ("paddingRight", "padding-right"),
    ("paddingBottom", "padding-bottom"),
    ("paddingLeft", "padding-left"),
    ("marginTop", "margin-top"),
    ("marginRight", "margin-right"),
    ("marginBottom", "margin-bottom"),
    ("marginLeft", "margin-left"),
    ("minWidth", "min-width"),
    ("minHeight", "min-height"),
    ("maxWidth", "max-width"),
    ("maxHeight", "max-height"),
    ("objectFit", "object-fit"),
    ("objectPosition", "object-position"),
    ("backgroundColor", "background-color"),
    ("borderTop", "border-top"),
    ("borderRight", "border-right"),
    ("borderBottom", "border-bottom"),
    ("borderLeft", "border-left"),
    ("borderTopStyle", "border-top-style"),
    ("borderRightStyle", "border-right-style"),
    ("borderBottomStyle", "border-bottom-style"),
    ("borderLeftStyle", "border-left-style"),
    ("borderTopWidth", "border-top-width"),
    ("borderRightWidth", "border-right-width"),
    ("borderBottomWidth", "border-bottom-width"),
    ("borderLeftWidth", "border-left-width"),
    ("borderTopColor", "border-top-color"),
    ("borderRightColor", "border-right-color"),
    ("borderBottomColor", "border-bottom-color"),
    ("borderLeftColor", "border-left-color"),
    ("borderColor", "border-color"),
    ("borderStyle", "border-style"),
    ("borderWidth", "border-width"),
    ("borderRadius", "border-radius"),
    ("outlineColor", "outline-color"),
    ("outlineStyle", "outline-style"),
    ("outlineWidth", "outline-width"),
    ("outlineOffset", "outline-offset"),
    ("fontFamily", "font-family"),
    ("fontSize", "font-size"),
    ("fontWeight", "font-weight"),
    ("lineHeight", "line-height"),
    ("letterSpacing", "letter-spacing"),
    ("fontVariantNumeric", "font-variant-numeric"),
    ("fontFeatureSettings", "font-feature-settings"),
    ("fontVariationSettings", "font-variation-settings"),
    ("fontStyle", "font-style"),
    ("fontStretch", "font-stretch"),
    ("textAlign", "text-align"),
    ("textTransform", "text-transform"),
    ("textDecoration", "text-decoration"),
    ("textDecorationLine", "text-decoration-line"),
    ("whiteSpace", "white-space"),
    ("textOverflow", "text-overflow"),
    ("overflowX", "overflow-x"),
    ("overflowY", "overflow-y"),
    ("boxShadow", "box-shadow"),
    ("textShadow", "text-shadow"),
    ("backdropFilter", "backdrop-filter"),
    ("mixBlendMode", "mix-blend-mode"),
    ("clipPath", "clip-path"),
    ("pointerEvents", "pointer-events"),
    ("userSelect", "user-select"),
    ("zIndex", "z-index"),
    ("transformOrigin", "transform-origin"),
    ("animationName", "animation-name"),
    ("animationDuration", "animation-duration"),
    ("animationDelay", "animation-delay"),
    ("animationTimingFunction", "animation-timing-function"),
    ("animationIterationCount", "animation-iteration-count"),
    ("animationFillMode", "animation-fill-mode"),
    ("animationDirection", "animation-direction"),
    ("animationPlayState", "animation-play-state"),
    ("transitionProperty", "transition-property"),
    ("transitionDuration", "transition-duration"),
    ("transitionDelay", "transition-delay"),
    ("transitionTimingFunction", "transition-timing-function"),
];
