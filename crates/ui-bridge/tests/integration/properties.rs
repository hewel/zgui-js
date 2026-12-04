use std::{cell::RefCell, collections::BTreeSet, rc::Rc};

use js_runtime::v8_helpers::alloc_string;
use ui_bridge::{HostPort, UiBridge, registry::NodeRegistry};
use zgui::{
    canvas::{self, CanvasToken},
    view::{AttrName, ClassName, DomHandle, HostHandle, NodeId, PropKey, UiState, stub::StubHost},
    vocab::{
        HasPopup, Invalid, Live, Orientation, Role, SemanticFlags, SortDirection, Toggled,
        prop::drawing,
    },
};
use zgui_dom::Document;
use zgui_view_dom::DocumentDom;

use super::common::{BridgeFixture, set_global};

fn prop_fixture(strict: bool) -> (BridgeFixture, NodeId) {
    let mut fx = if strict {
        BridgeFixture::strict(37, 100)
    } else {
        BridgeFixture::new(37, 100)
    };
    fx.script("const node = __zgui.createElement('control'); __zgui.insertNode(root, node, null); 'mounted'");
    let node = fx.child(0);
    (fx, node)
}

#[test]
fn classes_attributes_data_test_ids_and_invalid_props_follow_native_ownership() {
    let (mut fx, node) = prop_fixture(true);
    // Classes: ASCII whitespace split, dedup, replace, clear.
    fx.script(
        "__zgui.setProperty(node, 'class', '  alpha\\tbeta\\nalpha  gamma\\u00a0delta '); 'set'",
    );
    assert_eq!(
        fx.backend
            .classes(node)
            .iter()
            .map(|c| c.as_str())
            .collect::<Vec<_>>(),
        ["alpha", "beta", "gamma\u{a0}delta"]
    );
    for empty in ["null", "undefined"] {
        fx.script(&format!("__zgui.setProperty(node, 'class', 'old'); __zgui.setProperty(node, 'class', {empty}); 'clear'"));
        assert!(fx.backend.classes(node).is_empty());
    }

    // Typed attributes (`id`, `title`, `tabIndex` -> `tabindex`), data-* attributes.
    for empty in ["null", "undefined"] {
        fx.script("__zgui.setProperty(node, 'id', 'save'); __zgui.setProperty(node, 'title', 'Save'); __zgui.setProperty(node, 'tabIndex', -1); __zgui.setProperty(node, 'data-action', 'go'); 'set'");
        assert_eq!(fx.attribute(node, "id").as_deref(), Some("save"));
        assert_eq!(fx.attribute(node, "tabindex").as_deref(), Some("-1"));
        assert_eq!(fx.attribute(node, "tabIndex"), None);
        assert_eq!(fx.attribute(node, "data-action").as_deref(), Some("go"));
        fx.script(&format!("for (const n of ['id', 'title', 'tabIndex', 'data-action']) __zgui.setProperty(node, n, {empty}); 'clear'"));
        for name in ["id", "title", "tabindex", "data-action"] {
            assert_eq!(fx.attribute(node, name), None);
        }
    }
    fx.script("__zgui.setProperty(node, 'id', ''); __zgui.setProperty(node, 'tabIndex', 0); __zgui.setProperty(node, 'data-count-1_x', ''); 'empty'");
    assert_eq!(fx.attribute(node, "id").as_deref(), Some(""));
    assert_eq!(fx.attribute(node, "tabindex").as_deref(), Some("0"));
    assert_eq!(fx.attribute(node, "data-count-1_x").as_deref(), Some(""));

    // testId lives in bridge metadata without touching DOM revision or attributes.
    let rev = fx.backend.revision();
    fx.script("__zgui.setProperty(node, 'testId', 'save'); 'set'");
    let first = fx.bridge.snapshot(10);
    assert_eq!(first.nodes[1].test_id.as_deref(), Some("save"));
    assert_eq!(fx.backend.revision(), rev);
    assert_eq!(fx.attribute(node, "testId"), None);
    fx.script("__zgui.setProperty(node, 'testId', 'save'); 'same'");
    assert_eq!(fx.bridge.metadata_revision(), first.metadata_revision);
    fx.script("__zgui.setProperty(node, 'testId', 'renamed'); 'changed'");
    assert!(fx.bridge.metadata_revision() > first.metadata_revision);
    fx.script(r#"
        try { __zgui.setProperty(node, 'testId', '界'.repeat(171)); throw Error('accepted oversized'); }
        catch (e) { if (!String(e).includes('512 UTF-8 bytes')) throw e; }
        __zgui.setProperty(node, 'testId', null);
        'cleared'
    "#);
    assert_eq!(fx.bridge.snapshot(10).nodes[1].test_id, None);

    // Unsupported properties and wrong types throw without mutating existing state.
    fx.script("__zgui.setProperty(node, 'style', { height: '11px' }); __zgui.setProperty(node, 'disabled', true); 'seed'");
    fx.script(r#"
        const invalid = [
            ['unknown', null], ['children', 'bad'], ['ref', () => {}], ['value', 'no'], ['scrollTop', 12],
            ['class', 3], ['id', false], ['title', {}], ['disabled', 'false'], ['role', 'paragraph'],
            ['tabIndex', '0'], ['tabIndex', 0.5], ['tabIndex', Infinity], ['tabIndex', 2147483648],
            ['data-', 'v'], ['data-Upper', 'v'], ['data-sp ace', 'v'], ['data-action', 3],
            ['style', 12], ['style', []], ['style', { width: 12 }], ['style', { colour: 'red' }], ['--', 'red'], ['--x', false],
        ];
        for (const [name, value] of invalid) {
            let ok = false; try { __zgui.setProperty(node, name, value); } catch { ok = true; }
            if (!ok) throw Error(`accepted invalid ${name}: ${value}`);
        }
        'rejected'
    "#);
    assert_eq!(fx.style_of(node).0, BTreeSet::from(["height".into()]));
    assert!(fx.backend.ui_state(node).contains(UiState::DISABLED));

    // Internal `__zguiClass` and app `class` reconcile independently; legacy `className` rejected.
    let (mut soft, soft_node) = prop_fixture(false);
    soft.script("__zgui.setProperty(node, '__zguiClass', 'sdk inv'); __zgui.setProperty(node, 'class', 'app scoped'); 'ch'");
    assert_eq!(
        soft.backend.classes(soft_node),
        ["sdk", "inv", "app", "scoped"].map(ClassName::new)
    );
    soft.script("__zgui.setProperty(node, 'class', '  '); __zgui.setProperty(node, '__zguiClass', 'sdk2'); 'clear-app'");
    assert_eq!(
        soft.backend.classes(soft_node),
        ["sdk2"].map(ClassName::new)
    );
    let err = soft
        .try_script("__zgui.setProperty(node, 'className', 'legacy');")
        .unwrap_err();
    assert!(
        err.message
            .contains("unsupported native property: className"),
        "{}",
        err.message
    );
}

#[test]
fn inline_style_objects_strings_custom_props_and_ownership_share_one_native_block() {
    let (mut fx, node) = prop_fixture(true);
    // Object updates remove disappeared keys, restore longhands after shorthand removal, and preserve case-sensitive `--*`.
    fx.script("__zgui.setProperty(node, 'style', { width: '10px', height: '20px', '--Accent': '7px' }); 'init'");
    assert_eq!(
        fx.style_of(node).0,
        BTreeSet::from(["width".into(), "height".into(), "--Accent".into()])
    );
    fx.script("__zgui.setProperty(node, 'style', { padding: '1px', 'padding-left': '8px' }); __zgui.setProperty(node, 'style', { 'padding-left': '8px' }); 'restore'");
    assert_eq!(fx.style_of(node).0, BTreeSet::from(["padding-left".into()]));
    assert!(fx.style_of(node).1.contains("padding-left: 8px"));

    // Transitions between object, direct `--*`, string, and clear share one native block.
    fx.script("__zgui.setProperty(node, 'style', { '--Accent': '1px', '--accent': '2px' }); __zgui.setProperty(node, '--Accent', '3px'); 'direct'");
    assert!(fx.style_of(node).1.contains("--Accent: 3px"));
    fx.script("__zgui.setProperty(node, 'style', { '--Accent': '1px', '--accent': '2px' }); 'restore-obj'");
    assert!(fx.style_of(node).1.contains("--Accent: 1px"));
    fx.script("__zgui.setProperty(node, 'style', 'width: 10px'); __zgui.setProperty(node, '--direct', '4px'); __zgui.setProperty(node, 'style', 'width: 10px'); 'same-text'");
    assert_eq!(fx.style_of(node).0, BTreeSet::from(["width".into()]));
    fx.script("__zgui.setProperty(node, 'style', null); 'clear'");
    assert!(fx.style_of(node).0.is_empty());

    // Strict CSS string rejects recovered partial subset; unitless numbers & objectFit/objectPosition kebab+camelCase work.
    fx.script("__zgui.setProperty(node, 'style', 'height: 11px'); try { __zgui.setProperty(node, 'style', 'unknown-prop: nope; width: 10px; --ok: 3px'); } catch {} 'strict'");
    assert_eq!(fx.style_of(node).0, BTreeSet::from(["height".into()]));
    for (name, val) in [
        ("opacity", "0"),
        ("flexGrow", "1"),
        ("flexShrink", "0"),
        ("fontWeight", "700"),
        ("lineHeight", "1.5"),
        ("zIndex", "2"),
        ("order", "1"),
        ("scale", "1.25"),
    ] {
        fx.script(&format!(
            "__zgui.setProperty(node, 'style', {{{name}: {val}}}); 'unitless'"
        ));
        assert_eq!(fx.style_of(node).0.len(), 1, "{name}: {val}");
    }
    for (fit_k, pos_k) in [
        ("object-fit", "object-position"),
        ("objectFit", "objectPosition"),
    ] {
        fx.script(&format!("__zgui.setProperty(node, 'style', {{'{fit_k}': 'cover', '{pos_k}': 'center top'}}); 'img'"));
        assert_eq!(
            fx.style_of(node).0,
            BTreeSet::from(["object-fit".into(), "object-position".into()])
        );
        fx.script(&format!("try {{ __zgui.setProperty(node, 'style', {{ width: '3px', '{fit_k}': 1 }}); throw Error('bad'); }} catch (e) {{ if (!e.message.startsWith('STYLE_VALUE_INVALID:')) throw e; }} 'rej'"));
    }

    // Soft-mode transactions validate numbers, visual grammar, and `__zguiInvariantStyle` ownership before committing.
    let (mut soft, soft_node) = prop_fixture(false);
    soft.script(r#"
        __zgui.setProperty(node, '__zguiStyle', { width: '10px', '--Accent': 'default' });
        __zgui.setProperty(node, '__zguiInvariantStyle', { position: 'fixed' });
        __zgui.setProperty(node, 'style', { width: '20px', paddingLeft: '8px', opacity: 0, '--Accent': 0 });
        'init'
    "#);
    let accepted = soft.style_of(soft_node);
    for invalid in [
        "{ height: '30px', width: 0 }",
        "{ height: '30px', opacity: NaN }",
        "{ height: '30px', width: '10px; color: red' }",
        "'height:30px;width:invalid'",
        "{ width: '10px', boxShadow: '1px' }",
        "{ width: '10px', backdropFilter: 'blur(red)' }",
        "{ width: '10px', scale: Infinity }",
    ] {
        soft.script(&format!(
            "__zgui.setProperty(node, 'style', {invalid}); 'bad'"
        ));
        assert_eq!(soft.style_of(soft_node), accepted, "{invalid}");
        assert!(
            !soft.bridge.take_style_diagnostics().is_empty(),
            "{invalid}"
        );
    }
    soft.script(
        "__zgui.setProperty(node, 'style', 'width: 40px; position: relative !important'); 'string'",
    );
    assert!(
        soft.style_of(soft_node)
            .1
            .contains("position: fixed !important")
    );
    soft.script("__zgui.setProperty(node, 'style', null); 'clear'");
    assert_eq!(
        soft.style_of(soft_node).0,
        BTreeSet::from(["width".into(), "--Accent".into(), "position".into()])
    );
}

#[test]
fn style_getters_can_reenter_and_throw_atomically() {
    let (mut fx, node) = prop_fixture(true);
    fx.script(r#"
        __zgui.setProperty(node, 'style', { height: '11px' });
        __zgui.setProperty(node, 'style', {
            get width() {
                __zgui.setProperty(node, 'title', 'getter reentered');
                __zgui.setProperty(node, 'style', { height: '12px', '--nested': '7px' });
                __zgui.insertNode(node, __zgui.createTextNode('getter child'), null);
                return '30px';
            }
        });
        let ok = false;
        try { __zgui.setProperty(node, 'style', { height: '99px', get width() { throw new Error('getter failed'); } }); }
        catch (e) { ok = e.message === 'getter failed'; }
        if (!ok) throw Error('getter exception lost');
        'checked'
    "#);
    assert_eq!(
        fx.attribute(node, "title").as_deref(),
        Some("getter reentered")
    );
    assert_eq!(fx.backend.text_content(node), "getter child");
    assert_eq!(fx.style_of(node).0, BTreeSet::from(["width".into()]));
}

#[test]
fn semantic_properties_flags_enums_and_numeric_values_sync_and_clear() {
    let (mut fx, node) = prop_fixture(true);
    fx.dom.set_ui_state(node, UiState::HOVER, true);

    // Core role/label/description/disabled + independent release of final record.
    fx.script("__zgui.setProperty(node, 'role', 'button'); __zgui.setProperty(node, 'ariaLabel', 'Save'); __zgui.setProperty(node, 'ariaDescription', 'Writes'); __zgui.setProperty(node, 'disabled', true); 'set'");
    assert!(
        fx.backend
            .ui_state(node)
            .contains(UiState::DISABLED | UiState::HOVER)
    );
    let sem = fx.backend.semantics(node).unwrap();
    assert_eq!(
        (sem.role, sem.label.as_deref(), sem.description.as_deref()),
        (Role::Button, Some("Save"), Some("Writes"))
    );
    assert!(sem.flags.contains(SemanticFlags::DISABLED));
    fx.script("__zgui.setProperty(node, 'disabled', false); __zgui.setProperty(node, 'role', null); __zgui.setProperty(node, 'ariaLabel', undefined); __zgui.setProperty(node, 'ariaDescription', null); 'clear'");
    assert_eq!(fx.backend.semantics(node), None);
    assert_eq!(fx.backend.ui_state(node), UiState::HOVER);

    // Table-driven ARIA flags, tri-state checked, sort, orientation, live, numeric, level, hasPopup, shortcuts.
    fx.script(
        r#"
        __zgui.setProperty(node, 'role', 'columnHeader');
        __zgui.setProperty(node, 'checked', 'mixed');
        __zgui.setProperty(node, 'expanded', true);
        __zgui.setProperty(node, 'selected', false);
        __zgui.setProperty(node, 'required', true);
        __zgui.setProperty(node, 'invalid', true);
        __zgui.setProperty(node, 'ariaHidden', true);
        __zgui.setProperty(node, 'ariaModal', true);
        __zgui.setProperty(node, 'open', true);
        __zgui.setProperty(node, 'orientation', 'horizontal');
        __zgui.setProperty(node, 'ariaSort', 'ascending');
        __zgui.setProperty(node, 'ariaBusy', true);
        __zgui.setProperty(node, 'ariaLive', 'polite');
        __zgui.setProperty(node, 'ariaValueMin', 0);
        __zgui.setProperty(node, 'ariaValueMax', 100);
        __zgui.setProperty(node, 'ariaValueNow', 25.5);
        __zgui.setProperty(node, 'ariaValueStep', 0.5);
        __zgui.setProperty(node, 'ariaLevel', 3);
        __zgui.setProperty(node, 'ariaHasPopup', 'dialog');
        __zgui.setProperty(node, 'ariaKeyShortcuts', 'Control+S');
        'all-set'
    "#,
    );
    let state = fx.backend.ui_state(node);
    assert!(state.contains(
        UiState::INDETERMINATE
            | UiState::REQUIRED
            | UiState::INVALID
            | UiState::OPEN
            | UiState::HOVER
    ));
    let s = fx.backend.semantics(node).unwrap();
    assert_eq!(
        (s.toggled, s.expanded, s.selected, s.invalid),
        (
            Some(Toggled::Mixed),
            Some(true),
            Some(false),
            Some(Invalid::True)
        )
    );
    assert_eq!(
        (s.orientation, s.sort_direction, s.live, s.has_popup),
        (
            Some(Orientation::Horizontal),
            Some(SortDirection::Ascending),
            Some(Live::Polite),
            Some(HasPopup::Dialog)
        )
    );
    assert_eq!(
        (
            s.numeric.min,
            s.numeric.max,
            s.numeric.value,
            s.numeric.step
        ),
        (Some(0.0), Some(100.0), Some(25.5), Some(0.5))
    );
    assert_eq!(
        (s.position.level, s.keyboard_shortcut.as_deref()),
        (Some(3), Some("Control+S"))
    );
    assert!(s.flags.contains(
        SemanticFlags::REQUIRED
            | SemanticFlags::HIDDEN
            | SemanticFlags::MODAL
            | SemanticFlags::BUSY
    ));

    // Transitions & clears.
    fx.script(
        r#"
        __zgui.setProperty(node, 'checked', true);
        __zgui.setProperty(node, 'orientation', 'vertical');
        __zgui.setProperty(node, 'ariaSort', 'none');
        __zgui.setProperty(node, 'ariaLive', 'off');
        __zgui.setProperty(node, 'ariaLevel', 4294967295);
        __zgui.setProperty(node, 'ariaHasPopup', 'listbox');
        __zgui.setProperty(node, 'ariaKeyShortcuts', '');
        'updated'
    "#,
    );
    assert!(
        fx.backend.ui_state(node).contains(UiState::CHECKED)
            && !fx.backend.ui_state(node).contains(UiState::INDETERMINATE)
    );
    let s = fx.backend.semantics(node).unwrap();
    assert_eq!(
        (s.toggled, s.orientation, s.sort_direction, s.live),
        (
            Some(Toggled::True),
            Some(Orientation::Vertical),
            None,
            Some(Live::Off)
        )
    );
    assert_eq!(
        (
            s.position.level,
            s.has_popup,
            s.keyboard_shortcut.as_deref()
        ),
        (Some(u32::MAX as usize), Some(HasPopup::Listbox), Some(""))
    );

    // Invalid types/ranges throw atomically without disturbing semantics.
    fx.script(r#"
        for (const [name, bad, kind] of [
            ['checked', 'yes', TypeError], ['expanded', 'yes', TypeError], ['selected', 0, TypeError],
            ['open', 'open', TypeError], ['invalid', 'true', TypeError], ['required', 1, TypeError],
            ['ariaHidden', 'yes', TypeError], ['ariaModal', 0, TypeError], ['orientation', 'diagonal', TypeError],
            ['ariaLive', 'loud', TypeError], ['ariaValueNow', '50', TypeError], ['ariaValueMin', NaN, TypeError],
            ['ariaValueMax', Infinity, TypeError], ['ariaHasPopup', 'other', TypeError], ['ariaKeyShortcuts', 1, TypeError],
            ['ariaLevel', 0, RangeError], ['ariaLevel', 1.5, RangeError], ['ariaLevel', 4294967296, RangeError], ['ariaLevel', '3', TypeError],
        ]) {
            let ok = false; try { __zgui.setProperty(node, name, bad); } catch (e) { ok = e instanceof kind; }
            if (!ok) throw Error(`${name} accepted ${bad}`);
        }
        for (const name of ['checked', 'expanded', 'selected', 'required', 'invalid', 'ariaHidden', 'ariaModal', 'open', 'orientation', 'ariaSort', 'ariaBusy', 'ariaLive', 'ariaValueMin', 'ariaValueMax', 'ariaValueNow', 'ariaValueStep', 'ariaLevel', 'ariaHasPopup', 'ariaKeyShortcuts', 'role']) {
            __zgui.setProperty(node, name, null);
        }
        'cleared'
    "#);
    assert_eq!(fx.backend.semantics(node), None);
}

#[test]
fn semantic_relations_resolve_validate_and_bound_targets() {
    let (mut fx, node) = prop_fixture(true);
    fx.script(
        r#"
        const label = __zgui.createElement('label');
        const owned = __zgui.createElement('box');
        const textEl = __zgui.createElement('text');
        const rawText = __zgui.createTextNode('raw');
        __zgui.insertNode(textEl, rawText, null);
        __zgui.insertNode(root, label, null);
        __zgui.insertNode(root, owned, null);
        __zgui.insertNode(root, textEl, null);
        __zgui.setProperty(node, 'ariaLabelledBy', label);
        __zgui.setProperty(node, 'ariaOwns', [owned, label]);
        __zgui.setProperty(node, 'ariaDescribedBy', [label]);
        __zgui.setProperty(node, 'ariaControls', label);
        __zgui.setProperty(node, 'ariaRadioGroup', owned);
        __zgui.setProperty(node, 'ariaPopupFor', label);
        __zgui.setProperty(node, 'ariaActiveDescendant', owned);
        'related'
    "#,
    );
    let (label, owned, text_el) = (fx.child(1), fx.child(2), fx.child(3));
    let nid = |id: NodeId| zgui::vocab::NodeId(id.as_u64());
    let sem = fx.backend.semantics(node).unwrap();
    assert_eq!(sem.relations.labelled_by, [nid(label)]);
    assert_eq!(sem.relations.owns, [nid(owned), nid(label)]);
    assert_eq!(sem.relations.described_by, [nid(label)]);
    assert_eq!(sem.relations.controls, [nid(label)]);
    assert_eq!(sem.relations.radio_group, [nid(owned)]);
    assert_eq!(sem.relations.popup_for, Some(nid(label)));
    assert_eq!(sem.relations.active_descendant, Some(nid(owned)));

    // Guard against mutable `Array.isArray`, getter-mutated lengths, oversized arrays, scalar array getters, and raw-text nodes.
    fx.script(r#"
        const orig = Array.isArray;
        try {
            Array.isArray = () => true;
            let ok = false; try { __zgui.setProperty(node, 'ariaControls', { 0: label, length: 1 }); } catch (e) { ok = e instanceof TypeError; }
            if (!ok) throw Error('forged array-like accepted');
        } finally { Array.isArray = orig; }
        try { Array.isArray = () => false; __zgui.setProperty(node, 'ariaControls', [label]); } finally { Array.isArray = orig; }

        const mutating = [label];
        Object.defineProperty(mutating, 0, { get() { mutating.length = 0xffffffff; return label; } });
        __zgui.setProperty(node, 'ariaControls', mutating);

        let getterRan = false;
        const oversized = new Array(101);
        Object.defineProperty(oversized, 0, { get() { getterRan = true; return label; } });
        for (const bad of [oversized, new Array(0xffffffff)]) {
            let ok = false; try { __zgui.setProperty(node, 'ariaOwns', bad); } catch (e) { ok = e instanceof RangeError; }
            if (!ok || getterRan) throw Error('oversized relation array accepted or ran getter');
        }
        const scalarArr = [label];
        Object.defineProperty(scalarArr, 0, { get() { getterRan = true; return label; } });
        for (const prop of ['ariaPopupFor', 'ariaActiveDescendant']) {
            let ok = false; try { __zgui.setProperty(node, prop, scalarArr); } catch (e) { ok = e instanceof TypeError; }
            if (!ok || getterRan) throw Error(`scalar ${prop} accepted array or ran getter`);
        }
        for (const fn of [
            () => __zgui.setProperty(node, 'ariaActiveDescendant', rawText),
            () => __zgui.setProperty(rawText, 'ariaActiveDescendant', owned),
            () => __zgui.setProperty(node, 'ariaLabelledBy', [null]),
        ]) {
            let ok = false; try { fn(); } catch (e) { ok = e instanceof TypeError; }
            if (!ok) throw Error('invalid relation target accepted');
        }
        // <text> element IS a valid activeDescendant target; null/undefined clear.
        __zgui.setProperty(node, 'ariaActiveDescendant', textEl);
        'checked'
    "#);
    assert_eq!(
        fx.backend
            .semantics(node)
            .unwrap()
            .relations
            .active_descendant,
        Some(nid(text_el))
    );
    fx.script("__zgui.setProperty(node, 'ariaActiveDescendant', null); __zgui.setProperty(node, 'ariaPopupFor', undefined); 'cleared'");
    let sem = fx.backend.semantics(node).unwrap();
    assert_eq!(
        (sem.relations.active_descendant, sem.relations.popup_for),
        (None, None)
    );
}

#[test]
fn image_and_vector_properties_enforce_element_boundaries_and_svg_security() {
    let (mut fx, _) = prop_fixture(true);
    let heard = Rc::new(RefCell::new(Vec::new()));
    let changes = Rc::clone(&heard);
    fx.backend
        .set_attribute_hook(Rc::new(move |_, name, value| {
            if name.as_str() == "src" {
                changes.borrow_mut().push(value.map(str::to_owned));
            }
        }));
    let meta_svg = r#"<svg xmlns="http://www.w3.org/2000/svg" xmlns:meta="urn:metadata"><metadata><meta:image href="catalog.svg"/><meta:feImage href="catalog.png"/></metadata><rect width="8" height="8"/></svg>"#;
    fx.engine
        .with_context(|ctx| {
            let value = alloc_string(ctx, meta_svg)?;
            set_global(ctx, "metaSvg", value.into())
        })
        .unwrap();
    fx.script(r#"
        const image = __zgui.createElement('image');
        const vector = __zgui.createElement('vector');
        __zgui.insertNode(root, image, null);
        __zgui.insertNode(root, vector, null);
        __zgui.setProperty(image, 'src', 'assets/a.png');
        __zgui.setProperty(image, 'src', null);
        __zgui.setProperty(image, 'src', 'assets/b.png');
        __zgui.setProperty(image, 'src', undefined);
        __zgui.setProperty(vector, 'd', 'M0 0 L8 8');
        __zgui.setProperty(vector, 'viewBox', '0 0 16 16');
        __zgui.setProperty(vector, 'svg', metaSvg);

        // Reject children on leaf elements, wrong-element targets, oversized src, XXE/host-FS SVG images, and non-SVG roots.
        for (const fn of [
            () => __zgui.insertNode(image, __zgui.createTextNode('x'), null),
            () => __zgui.insertNode(vector, __zgui.createTextNode('x'), null),
            () => __zgui.setProperty(node, 'src', 'a.png'),
            () => __zgui.setProperty(image, 'src', 'x'.repeat(4097)),
            () => __zgui.setProperty(node, 'd', 'M1 1'),
            () => __zgui.setProperty(node, 'svg', '<svg/>'),
        ]) {
            let threw = false; try { fn(); } catch { threw = true; }
            if (!threw) throw Error('invalid image/vector mutation accepted');
        }
        for (const badSvg of [
            '<svg xmlns:s="http://www.w3.org/2000/svg"><s:image href="host.svg"/></svg>',
            '<svg><filter id="f"><feImage href="host.png"/></filter></svg>',
            '<!DOCTYPE svg [<!ENTITY x "<image/>">]><svg>&x;</svg>',
            '<html><body/></html>',
            '<svg xmlns="urn:not-svg"/>',
        ]) {
            let ok = false; try { __zgui.setProperty(vector, 'svg', badSvg); } catch (e) { ok = e instanceof TypeError; }
            if (!ok) throw Error('unsafe or non-SVG document accepted: ' + badSvg);
        }
        'checked'
    "#);
    let vector = fx.child(2);
    assert_eq!(
        &*heard.borrow(),
        &[
            Some("assets/a.png".into()),
            None,
            Some("assets/b.png".into()),
            None
        ]
    );
    assert_eq!(
        fx.backend
            .property(vector, PropKey::new(drawing::PATHS))
            .as_str(),
        Some("M0 0 L8 8")
    );
    assert_eq!(
        fx.backend
            .property(vector, PropKey::new(drawing::DOCUMENT))
            .as_str(),
        Some(meta_svg)
    );
    assert_eq!(fx.backend.attribute(vector, AttrName::new("svg")), None);

    fx.bridge.begin_stop();
    fx.script("let ok=false; try{__zgui.setProperty(image,'src','late.png');}catch(e){ok=e instanceof ReferenceError;} if(!ok) throw Error('stop'); __zgui.setProperty(image,'src',null); 'ok'");
}

#[test]
fn retained_canvas_lifecycle_validation_gradients_dashes_and_foreign_isolation() {
    let (mut fx, _) = prop_fixture(true);
    // Install a foreign bridge in the same JS context to prove cross-bridge canvas handles cannot bind.
    let foreign_doc = Rc::new(RefCell::new(Document::new()));
    let foreign_dom = Rc::new(DocumentDom::new(foreign_doc));
    let foreign = UiBridge::new(
        NodeRegistry::new(
            DomHandle::from_rc(foreign_dom.clone()),
            foreign_dom.root_node(),
            38,
            1,
            100,
        ),
        HostHandle::new(StubHost::default()),
        HostPort::queued(),
    );
    fx.engine
        .with_context(|ctx| {
            let api = foreign.api(ctx)?;
            set_global(ctx, "foreignApi", api.into())
        })
        .unwrap();
    foreign
        .run_turn(fx.engine.turn(), |_, js| {
            js.evaluate_script("globalThis.foreignScene = foreignApi.createCanvasScene(); 'ok'")
        })
        .unwrap();

    fx.script(r#"
        const scene = __zgui.createCanvasScene();
        const next = __zgui.createCanvasScene();
        const vA = __zgui.createElement('vector'), vB = __zgui.createElement('vector');
        __zgui.insertNode(root, vA, null);
        __zgui.insertNode(root, vB, null);
        __zgui.setProperty(vA, 'canvas', scene);
        __zgui.setProperty(vB, 'canvas', scene);

        const linear = { kind: 'linear', x0: 0, y0: 0, x1: 100, y1: 0, stops: [{ offset: 0, color: '#f00' }, { offset: 1, color: '#00f' }] };
        const radial = { kind: 'radial', cx: 50, cy: 50, radius: 40, repeating: true, stops: [{ offset: 0, color: '#fff' }, { offset: 1, color: '#000' }] };
        const path = { kind: 'path', fill: '#123', segments: [
            { kind: 'moveTo', x: 0, y: 0 }, { kind: 'lineTo', x: 3, y: 0 },
            { kind: 'quadTo', cx: 8, cy: 1, x: 10, y: 4 },
            { kind: 'cubicTo', c1x: 7, c1y: 8, c2x: 1, c2y: 8, x: 0, y: 4 }, { kind: 'close' },
        ]};
        scene.update([
            { kind: 'roundedRect', x: 0, y: 0, width: 10, height: 12, radius: 2, fill: linear },
            { kind: 'circle', x: 50, y: 50, radius: 40, fill: radial, stroke: { color: linear, width: 4, lineCap: 'round', lineJoin: 'bevel', lineDash: [8, 4], lineDashOffset: 1000004 } },
            path,
        ]);

        // Atomic validation rejects malformed commands, gradients, dashes, transforms, forged/foreign handles.
        const huge = []; huge.length = 4294967295;
        const badUpdates = [
            [huge], [[{ ...path, segments: huge }]], [[{ ...path, segments: [{ kind: 'lineTo', x: 1, y: 2 }] }]],
            [[{ kind: 'unknown' }]], [[{ kind: 'rect', x: 0, y: 0, width: Infinity, height: 1, fill: '#123' }]],
            [[{ kind: 'rect', x: 0, y: 0, width: 10, height: 10, fill: 'red' }]],
            [[{ kind: 'rect', x: 0, y: 0, width: 10, height: 10, fill: { kind: 'linear', x0: 0, y0: 0, x1: 10, y1: 0, stops: [{ offset: 0.8, color: '#fff' }, { offset: 0.2, color: '#000' }] } }]],
            [[{ kind: 'rect', x: 0, y: 0, width: 10, height: 10, fill: { kind: 'radial', cx: 5, cy: 5, radius: 0, stops: [{ offset: 0, color: '#fff' }, { offset: 1, color: '#000' }] } }]],
            [[{ kind: 'rect', x: 0, y: 0, width: 10, height: 10, stroke: { color: '#fff', width: 2, lineCap: 'invalid' } }]],
            [[{ kind: 'rect', x: 0, y: 0, width: 10, height: 10, stroke: { color: '#fff', width: 2, lineDash: [0, 0] } }]],
            [[{ kind: 'rect', x: 0, y: 0, width: 100000, height: 100000, stroke: { color: '#fff', width: 2, lineDash: [0.01, 0.01] } }]],
            [null, [1, 0, 0, 1, NaN, 0]],
        ];
        for (const [cmds, xf] of badUpdates) {
            let ok = false; try { scene.update(cmds, xf); } catch (e) { ok = e instanceof TypeError || e instanceof RangeError; }
            if (!ok) throw Error('accepted invalid canvas update');
        }
        for (const fn of [
            () => __zgui.setProperty(node, 'canvas', scene),
            () => __zgui.setProperty(vA, 'canvas', { token: scene.token }),
            () => __zgui.setProperty(vA, 'canvas', foreignScene),
        ]) {
            let threw = false; try { fn(); } catch { threw = true; }
            if (!threw) throw Error('accepted invalid canvas binding');
        }
        // Rebind vB to next, transform scene (view-only).
        __zgui.setProperty(vB, 'canvas', next);
        scene.update(null, [1, 0, 0, 1, 8, 5]);
        globalThis.scene = scene;
        globalThis.vA = vA;
        'ok'
    "#);
    let (v_a, v_b) = (fx.child(1), fx.child(2));
    let packed = |fx: &BridgeFixture, n| {
        fx.backend
            .property(n, PropKey::new(drawing::CANVAS))
            .as_integer()
            .map(drawing::canvas_ref)
    };
    let view = |fx: &BridgeFixture, n| {
        fx.backend
            .property(n, PropKey::new(drawing::CANVAS_VIEW))
            .as_integer()
    };
    let (token, rev) = packed(&fx, v_a).unwrap();
    let (next_token, next_rev) = packed(&fx, v_b).unwrap();
    assert_eq!(
        (rev, view(&fx, v_a), next_rev, view(&fx, v_b)),
        (1, Some(1), 0, Some(0))
    );
    assert_ne!(token, next_token);
    {
        let resolved = canvas::resolve(CanvasToken(token)).unwrap();
        let guard = resolved.lock().unwrap();
        assert_eq!(guard.shapes().len(), 3);
        let dashed = guard.shapes()[1].stroke.as_ref().unwrap();
        assert_eq!(dashed.style.dash_pattern.as_slice(), &[8.0, 4.0]);
        assert!((dashed.style.dash_offset - (1_000_004.0f64).rem_euclid(12.0)).abs() < 1e-6);
        assert_eq!(dashed.style.start_cap, zgui::scene::kurbo::Cap::Round);
        assert_eq!(dashed.style.join, zgui::scene::kurbo::Join::Bevel);
    }

    // Scene dispose unbinds and unregisters; bridge dispose drops remaining scenes.
    fx.script("scene.dispose(); scene.dispose(); let ok=false; try{scene.update([]);}catch{ok=true;} if(!ok) throw Error('post-dispose'); 'ok'");
    assert_eq!((packed(&fx, v_a), view(&fx, v_a)), (None, None));
    assert!(canvas::resolve(CanvasToken(token)).is_none());
    assert!(canvas::resolve(CanvasToken(next_token)).is_some());
    fx.bridge.dispose();
    foreign.dispose();
    assert!(canvas::resolve(CanvasToken(next_token)).is_none());
}

#[test]
fn extracted_canvas_methods_keep_the_lease_and_revalidate_after_getters() {
    let mut fx = BridgeFixture::new(38, 20);
    let token: u32 = fx
        .script(
            r#"
        const vector = __zgui.createElement('vector');
        __zgui.insertNode(root, vector, null);
        globalThis.bound = (() => {
            const scene = __zgui.createCanvasScene();
            const descriptor = Object.getOwnPropertyDescriptor(scene, 'token');
            if (!Object.keys(scene).includes('token') || !descriptor.enumerable ||
                descriptor.writable || descriptor.configurable || Reflect.set(scene, 'token', 0)) {
                throw Error('canvas token is not read-only and enumerable');
            }
            __zgui.setProperty(vector, 'canvas', scene);
            const { update, dispose, token } = scene;
            return { update, dispose, token };
        })();
        const { update } = bound;
        const backing = new Uint8Array([0xff, 0xff, 0x5a, 0x43, 0x56, 0x31, 0, 0, 0, 0, 0xff]);
        const transform = new Float32Array([99, 1, 0, 0, 1, 10, 20, 99]);
        update(backing.subarray(2, 10), transform.subarray(1, 7));
        String(bound.token)
    "#,
        )
        .parse()
        .unwrap();
    let node = fx.child(0);
    let property =
        |fx: &BridgeFixture, name| fx.backend.property(node, PropKey::new(name)).as_integer();
    assert_eq!(
        property(&fx, drawing::CANVAS).map(drawing::canvas_ref),
        Some((token, 1))
    );
    assert_eq!(property(&fx, drawing::CANVAS_VIEW), Some(1));
    fx.script(r#"
        const { update: again, dispose } = bound;
        const command = { kind: 'rect', x: 0, y: 0, width: 1, height: 1,
            get fill() { dispose(); return '#fff'; } };
        try { again([command]); throw Error('committed after disposal'); }
        catch (error) {
            if (!(error instanceof ReferenceError) || !error.message.includes('disposed')) throw error;
        }
        dispose();
        'disposed'
    "#);
    assert_eq!(property(&fx, drawing::CANVAS), None);
    assert!(canvas::resolve(CanvasToken(token)).is_none());
}

#[test]
fn rust_panics_in_static_bridge_callbacks_terminate_and_abort_turn() {
    let mut fx = BridgeFixture::new(38, 20);
    fx.backend.set_attribute_hook(Rc::new(|_, name, _| {
        assert_ne!(
            name.as_str(),
            "data-zgui-source",
            "native attribute hook panicked"
        );
    }));
    let error = fx
        .try_script(
            r#"
            globalThis.progress = 'before';
            const node = __zgui.createElement('image');
            __zgui.insertNode(root, node, null);
            try {
                __zgui.setProperty(node, 'data-zgui-source', 'test');
            } catch (e) {
                progress = 'caught';
            } finally {
                progress = 'finally';
            }
            progress = 'after';
            __zgui.insertNode(root, __zgui.createTextNode('must not run'), null);
            'not reached'
            "#,
        )
        .unwrap_err();
    assert_eq!(error.kind, js_runtime::DiagnosticKind::Interrupted);
    assert_eq!(fx.engine.evaluate_script("progress").unwrap(), "before");
    assert!(fx.bridge.is_disposed());
    assert_eq!(fx.bridge.live_count(), 0);
    assert!(fx.backend.children(fx.root).is_empty());
}

#[test]
fn caught_construction_errors_reclaim_unpublished_subtrees_and_listeners() {
    let mut fx = BridgeFixture::strict(38, 4);
    let baseline = fx.document.borrow().len();
    fx.script(
        r#"
        const marker = new Error('throwing props getter');
        const props = { onClick() {}, onDrop() {}, get class() { throw marker; } };
        const templates = [true, 'width: definitely-invalid'].map(style => __zgui.compileTemplate({
            n: [{ t: 0, p: -1 }, { t: -1, p: 0, x: 'unpublished' },
                { t: 4, p: 0, a: ['style', style] }],
            e: [0, 2],
        }));
        for (let i = 0; i < 8; i++) {
            for (const construct of [
                () => __zgui.createElementWithProps(0, props),
                () => __zgui.createElementWithText(4, props, 'unpublished'),
            ]) {
                try { construct(); throw Error('expected the props getter to throw'); }
                catch (e) { if (e !== marker) throw e; }
            }
            for (const [index, id] of templates.entries()) {
                const code = index === 0 ? 'STYLE_VALUE_INVALID:' : 'STYLE_PARSE_INVALID:';
                try { __zgui.instantiateTemplate(id); throw Error('expected strict style rejection'); }
                catch (e) { if (!(e instanceof TypeError) || !e.message.startsWith(code)) throw e; }
            }
        }
        'reclaimed'
        "#,
    );
    assert_eq!(fx.bridge.live_count(), 0);
    assert_eq!(fx.bridge.wrapper_count(), 1);
    assert_eq!(fx.bridge.callback_count(), 0);
    assert_eq!(fx.backend.handler_count(), 0);
    fx.backend.end_frame();
    assert_eq!(fx.document.borrow().len(), baseline);
}

#[test]
fn canvas_budgets_enforce_scene_shape_and_segment_limits() {
    // 1. 256-scene session limit + disposal slot reclamation.
    let (mut fx, _) = prop_fixture(true);
    fx.script(r#"
        const scenes = Array.from({ length: 256 }, () => __zgui.createCanvasScene());
        const reject = () => { try { __zgui.createCanvasScene(); } catch (e) { if (e instanceof RangeError) return; throw e; } throw Error('over'); };
        reject();
        scenes[0].dispose(); scenes[0].dispose();
        if (__zgui.createCanvasScene().token === scenes[0].token) throw Error('reused token');
        reject(); 'ok'
    "#);
    assert_eq!(fx.bridge.canvas_scene_count(), 256);
    fx.bridge.dispose();

    // 2. Shared shape (8192) & segment (32768) budgets reject atomically and reclaim on clear/dispose.
    let (mut fx, _) = prop_fixture(true);
    fx.script(r#"
        const [s1, s2, extra] = [__zgui.createCanvasScene(), __zgui.createCanvasScene(), __zgui.createCanvasScene()];
        const line = { kind: 'path', segments: [{ kind: 'moveTo', x: 0, y: 0 }, { kind: 'lineTo', x: 8, y: 8 }], stroke: { color: '#123', width: 1 } };
        const shapeBatch = Array(4096).fill(line);
        s1.update(shapeBatch); s2.update(shapeBatch);
        let ok = false; try { extra.update([line]); } catch (e) { ok = e instanceof RangeError; }
        if (!ok) throw Error('shape budget exceeded');
        s1.update([]); extra.update(shapeBatch); s2.dispose(); s1.update([]); extra.update([]);

        const target = __zgui.createCanvasScene();
        const v = __zgui.createElement('vector');
        __zgui.insertNode(root, v, null);
        __zgui.setProperty(v, 'canvas', target);
        const segs = Array(16384).fill({ kind: 'lineTo', x: 8, y: 8 });
        segs[0] = { kind: 'moveTo', x: 0, y: 0 };
        const segBatch = [{ kind: 'path', fill: '#123', segments: segs }];
        const s3 = __zgui.createCanvasScene();
        s1.update(segBatch); s3.update(segBatch);
        ok = false; try { target.update([{ kind: 'rect', x: 0, y: 0, width: 8, height: 8, fill: '#123' }], [1, 0, 0, 1, 8, 5]); } catch (e) { ok = e instanceof RangeError; }
        if (!ok) throw Error('segment budget exceeded');
        'checked'
    "#);
    let v = fx.child(1);
    assert_eq!(
        fx.backend
            .property(v, PropKey::new(drawing::CANVAS))
            .as_integer()
            .map(drawing::canvas_ref)
            .map(|(_, r)| r),
        Some(0)
    );
    assert_eq!(
        fx.backend
            .property(v, PropKey::new(drawing::CANVAS_VIEW))
            .as_integer(),
        Some(0)
    );
    fx.script(
        "s1.update([]); target.update(segBatch); s3.dispose(); s1.update(segBatch); 'reclaimed'",
    );
}

#[test]
fn class_state_transitions_dedup_flip_flop_and_dual_channel_clear_preserve_native_classes() {
    let mut fx = BridgeFixture::new(59, 100);
    fx.script(
        r#"
        globalThis.el = __zgui.createElement('box');
        __zgui.setProperty(el, 'class', '  card  ');
        __zgui.insertNode(root, el, null);
        't1'
    "#,
    );
    let node = fx.child(0);
    assert_eq!(fx.backend.classes(node), vec!["card"]);

    // Same-turn flip-flop back to the synced single-channel value skips native writes.
    let rev_before = fx.backend.revision();
    fx.script(
        r#"
        __zgui.setPropertyId(el, 0, 'card');
        __zgui.setPropertyId(el, 0, 'other');
        __zgui.setPropertyId(el, 0, 'card');
        't2'
    "#,
    );
    assert_eq!(
        fx.backend.revision(),
        rev_before,
        "same-turn flip-flop back to committed class must skip native write"
    );
    assert_eq!(fx.backend.classes(node), vec!["card"]);

    // Adding internal SDK channel orders internal before canonical with dedup, then independent clear restores single channel.
    fx.script(
        r#"
        __zgui.setPropertyId(el, 0, 'card extra');
        __zgui.setPropertyId(el, 1, 'sdk-base card sdk-base');
        't3'
    "#,
    );
    assert_eq!(fx.backend.classes(node), vec!["sdk-base", "card", "extra"]);

    fx.script(
        r#"
        __zgui.setPropertyId(el, 0, null);
        't4'
    "#,
    );
    assert_eq!(fx.backend.classes(node), vec!["sdk-base", "card"]);

    // Clearing the remaining channel clears native classes completely and subsequent re-add works cleanly.
    fx.script(
        r#"
        __zgui.setPropertyId(el, 1, '   ');
        't5'
    "#,
    );
    assert!(fx.backend.classes(node).is_empty());

    fx.script(
        r#"
        __zgui.setPropertyId(el, 0, 'alpha beta alpha');
        't6'
    "#,
    );
    assert_eq!(fx.backend.classes(node), vec!["alpha", "beta"]);
}
