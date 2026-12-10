//! What an element's own declarations do to the block and to the engine's hint.

use style::invalidation::element::restyle_hints::RestyleHint;
use zgui_interned::{CustomPropertyName, ElementName};

use crate::arena::document::Document;
use crate::id::node_key::NodeIndex;
use crate::mutate::filter::EverythingMatters;
use crate::node::kind::NodeKind;

use super::InlineStyle;
/// A document with one element, styled once so a hint has somewhere to land.
fn one() -> (Document, NodeIndex) {
    let mut document = Document::new();
    let root = document.append(
        document.document_index(),
        NodeKind::Element,
        ElementName::new("root"),
    );
    document.node(root).establish_style_data();
    (document, root)
}

/// How many declarations `node` carries of its own.
fn declarations(document: &Document, node: NodeIndex) -> usize {
    let key = document.store().key_of(node);
    let guard = document.store().lock().read();
    document
        .store()
        .columns()
        .inline_style
        .get(key)
        .and_then(Option::as_ref)
        .map_or(0, |block| block.read_with(&guard).len())
}

/// The hint the element is carrying.
fn hint(document: &Document, node: NodeIndex) -> RestyleHint {
    document
        .node(node)
        .borrow_style_data()
        .expect("the element has data")
        .hint
}

#[test]
fn inline_style_text_replaces_the_whole_block_and_asks_for_a_cascade_only() {
    let (document, root) = one();
    document
        .edit(&EverythingMatters, |edit| {
            edit.set_inline_style(root, Some("color: red; display: flex"));
        })
        .expect("not poisoned");
    assert_eq!(declarations(&document, root), 2);
    assert!(hint(&document, root).contains(RestyleHint::RESTYLE_STYLE_ATTRIBUTE));
    assert!(!hint(&document, root).contains(RestyleHint::RESTYLE_SELF));

    document
        .edit(&EverythingMatters, |edit| {
            edit.set_inline_style(root, None);
        })
        .expect("not poisoned");
    assert_eq!(declarations(&document, root), 0);
}

#[test]
fn one_property_is_replaced_without_disturbing_the_others() {
    let (document, root) = one();
    document
        .edit(&EverythingMatters, |edit| {
            assert!(edit.set_style_property(root, "color", Some("red")));
            assert!(edit.set_style_property(root, "display", Some("flex")));
            assert!(edit.set_style_property(root, "color", Some("blue")));
        })
        .expect("not poisoned");
    assert_eq!(declarations(&document, root), 2);

    document
        .edit(&EverythingMatters, |edit| {
            assert!(edit.set_style_property(root, "color", None));
        })
        .expect("not poisoned");
    assert_eq!(declarations(&document, root), 1);
}

/// The whole point of the return value: `vector { fill: red }` has to be reportable, and a
/// property gated to another engine is not a property this build has.
#[test]
fn a_property_this_build_does_not_have_is_refused_rather_than_dropped_silently() {
    let (document, root) = one();
    document
        .edit(&EverythingMatters, |edit| {
            assert!(!edit.set_style_property(root, "fill", Some("red")));
            assert!(!edit.set_style_property(root, "stroke-width", Some("2px")));
            assert!(!edit.set_style_property(root, "colour", Some("red")));
            assert!(!edit.set_style_property(root, "color", Some("not-a-colour")));
        })
        .expect("not poisoned");
    assert_eq!(declarations(&document, root), 0);
}

#[test]
fn a_custom_property_re_cascades_the_element_and_tells_nothing_below() {
    let (document, root) = one();
    document
        .edit(&EverythingMatters, |edit| {
            assert!(edit.set_custom_property(
                root,
                CustomPropertyName::new("zgui-fill"),
                Some("red")
            ));
        })
        .expect("not poisoned");
    assert_eq!(declarations(&document, root), 1);
    assert!(hint(&document, root).contains(RestyleHint::RESTYLE_STYLE_ATTRIBUTE));
    assert!(
        !hint(&document, root).contains(RestyleHint::RECASCADE_DESCENDANTS),
        "the traversal hands the new map down by name; a blanket recascade is what it replaces"
    );
}

#[test]
fn writing_the_same_declaration_twice_asks_the_engine_for_nothing_the_second_time() {
    let (document, root) = one();
    document
        .edit(&EverythingMatters, |edit| {
            edit.set_style_property(root, "color", None);
        })
        .expect("not poisoned");
    assert!(
        hint(&document, root).is_empty(),
        "removing a declaration that was never there is not a change"
    );
}

#[test]
fn inline_transaction_rejects_the_whole_map_before_committing() {
    let (document, root) = one();
    document.edit(&EverythingMatters, |edit| {
        edit.replace_inline_style(root, [InlineStyle::Text("height: 11px; --Accent: 7")]).unwrap();
    }).expect("not poisoned");
    for invalid in [
        "width: 30px; height: NaNpx",
        "color: blue; unknown-property: red",
        "color: blue; width: invalid",
        "background: url('not-supported.png')",
        "--dynamic: NaNpx",
        "--dynamic: Infinitypx",
        "--dynamic: 1e999px",
        "--image: image-set('not-supported.png' 1x)",
    ] {
        document.edit(&EverythingMatters, |edit| {
            assert!(edit.replace_inline_style(root, [InlineStyle::Text(invalid)]).is_err(), "{invalid}");
        }).expect("not poisoned");
        assert_eq!(declarations(&document, root), 2, "{invalid}");
    }
    document.edit(&EverythingMatters, |edit| {
        edit.replace_inline_style(root, [InlineStyle::Text("padding: 1px; padding-left: 8px")]).unwrap();
        edit.replace_inline_style(root, [InlineStyle::Text("padding-left: 8px")]).unwrap();
    }).expect("not poisoned");
    assert_eq!(declarations(&document, root), 1);
    document.edit(&EverythingMatters, |edit| {
        edit.replace_inline_style(root, []).unwrap();
    }).expect("not poisoned");
    assert_eq!(declarations(&document, root), 0);
}

#[test]
fn inline_transaction_isolates_values_and_ownership_blocks() {
    let (document, root) = one();
    document.edit(&EverythingMatters, |edit| {
        edit.replace_inline_style(root, [
            InlineStyle::Text("position: relative !important; /*"),
            InlineStyle::Declaration("width", "10px/*", false),
            InlineStyle::Declaration("height", "20px", false),
            InlineStyle::Declaration("position", "fixed", true),
        ]).unwrap();
    }).expect("not poisoned");
    assert_eq!(declarations(&document, root), 3);
    document.edit(&EverythingMatters, |edit| {
        assert!(edit.replace_inline_style(root, [
            InlineStyle::Declaration("width", "30px", false),
            InlineStyle::Declaration("height", "20px; color:red", false),
        ]).is_err());
    }).expect("not poisoned");
    assert_eq!(declarations(&document, root), 3);
}

/// The address of the block `node` carries, if it carries one.
fn block_address(document: &Document, node: NodeIndex) -> Option<usize> {
    let key = document.store().key_of(node);
    document
        .store()
        .columns()
        .inline_style
        .get(key)
        .and_then(Option::as_ref)
        .map(|block| core::ptr::from_ref(&**block) as usize)
}

#[test]
fn two_elements_that_state_one_declaration_share_its_block() {
    let (mut document, root) = one();
    let other = document.append(root, NodeKind::Element, ElementName::new("row"));
    document
        .edit(&EverythingMatters, |edit| {
            assert!(edit.set_style_property(root, "width", Some("37%")));
            assert!(edit.set_style_property(other, "width", Some("37%")));
        })
        .expect("not poisoned");
    assert!(block_address(&document, root).is_some());
    assert_eq!(
        block_address(&document, root),
        block_address(&document, other),
        "the style engine shares a style between elements that hold one block"
    );
}

#[test]
fn a_write_into_a_shared_block_changes_one_element() {
    let (mut document, root) = one();
    let other = document.append(root, NodeKind::Element, ElementName::new("row"));
    document
        .edit(&EverythingMatters, |edit| {
            edit.set_style_property(root, "width", Some("37%"));
            edit.set_style_property(other, "width", Some("37%"));
            // A second declaration, a changed value and a removal: each goes into a copy.
            edit.set_style_property(root, "color", Some("red"));
        })
        .expect("not poisoned");
    assert_eq!(declarations(&document, root), 2);
    assert_eq!(
        declarations(&document, other),
        1,
        "the other element kept its block"
    );
    assert_ne!(
        block_address(&document, root),
        block_address(&document, other)
    );

    let third = document.append(root, NodeKind::Element, ElementName::new("row"));
    document
        .edit(&EverythingMatters, |edit| {
            edit.set_style_property(third, "width", Some("37%"));
            edit.set_style_property(third, "width", None);
        })
        .expect("not poisoned");
    assert_eq!(declarations(&document, third), 0);
    assert_eq!(
        declarations(&document, other),
        1,
        "a removal left the shared block whole"
    );
}

#[test]
fn restating_a_shared_declaration_is_no_change() {
    let (mut document, root) = one();
    let other = document.append(root, NodeKind::Element, ElementName::new("row"));
    document
        .edit(&EverythingMatters, |edit| {
            edit.set_style_property(root, "width", Some("37%"));
            edit.set_style_property(other, "width", Some("37%"));
        })
        .expect("not poisoned");
    let before = block_address(&document, root);
    document
        .edit(&EverythingMatters, |edit| {
            edit.set_style_property(root, "width", Some("37%"));
        })
        .expect("not poisoned");
    assert_eq!(
        block_address(&document, root),
        before,
        "no copy for a write that changes nothing"
    );
}

#[test]
fn strict_replace_inline_style_shares_single_and_small_multi_entry_blocks() {
    let (mut document, root) = one();
    let other = document.append(root, NodeKind::Element, ElementName::new("row"));
    let row_style = [
        InlineStyle::Declaration("width", "100%", false),
        InlineStyle::Declaration("flex-shrink", "0", false),
    ];
    document
        .edit(&EverythingMatters, |edit| {
            edit.replace_inline_style(root, row_style.iter().copied()).unwrap();
            edit.replace_inline_style(other, row_style.iter().copied()).unwrap();
        })
        .expect("not poisoned");
    let shared = block_address(&document, root);
    assert!(shared.is_some());
    assert_eq!(
        shared,
        block_address(&document, other),
        "identical multi-declaration strict blocks must share one StyleBlock"
    );

    // Re-applying the exact same shared block skips recascade.
    document
        .node(root)
        .mutate_style_data()
        .expect("the element has data")
        .hint = RestyleHint::empty();
    document
        .edit(&EverythingMatters, |edit| {
            edit.replace_inline_style(root, row_style.iter().copied()).unwrap();
        })
        .expect("not poisoned");
    assert_eq!(block_address(&document, root), shared);
    assert!(
        hint(&document, root).is_empty(),
        "re-stating an identical shared strict block must not trigger a recascade"
    );

    // Single style text entries also share.
    let text_a = document.append(root, NodeKind::Element, ElementName::new("box"));
    let text_b = document.append(root, NodeKind::Element, ElementName::new("box"));
    document
        .edit(&EverythingMatters, |edit| {
            edit.replace_inline_style(text_a, [InlineStyle::Text("color: red; padding-top: 4px")]).unwrap();
            edit.replace_inline_style(text_b, [InlineStyle::Text("color: red; padding-top: 4px")]).unwrap();
        })
        .expect("not poisoned");
    assert_eq!(
        block_address(&document, text_a),
        block_address(&document, text_b),
        "identical strict style text must share one StyleBlock"
    );
}

#[test]
fn strict_shared_blocks_isolate_from_non_strict_cache_and_preserve_cow() {
    let (mut document, root) = one();
    let other = document.append(root, NodeKind::Element, ElementName::new("row"));
    document
        .edit(&EverythingMatters, |edit| {
            edit.replace_inline_style(root, [InlineStyle::Declaration("width", "37%", false)]).unwrap();
            edit.replace_inline_style(other, [InlineStyle::Declaration("width", "37%", false)]).unwrap();
            // Mutating one element through set_style_property must copy-on-write.
            assert!(edit.set_style_property(root, "color", Some("red")));
        })
        .expect("not poisoned");
    assert_eq!(declarations(&document, root), 2);
    assert_eq!(declarations(&document, other), 1, "COW must keep the peer element untouched");
    assert_ne!(block_address(&document, root), block_address(&document, other));

    // A non-strict property write that strict validation forbids must never enter the strict cache.
    let non_strict = document.append(root, NodeKind::Element, ElementName::new("box"));
    let strict_peer = document.append(root, NodeKind::Element, ElementName::new("box"));
    document
        .edit(&EverythingMatters, |edit| {
            assert!(edit.set_style_property(non_strict, "--dyn", Some("NaNpx")));
            assert!(
                edit.replace_inline_style(
                    strict_peer,
                    [InlineStyle::Declaration("--dyn", "NaNpx", false)],
                )
                .is_err(),
                "strict replace_inline_style must never reuse a non-strict cached block"
            );
        })
        .expect("not poisoned");
    assert_eq!(declarations(&document, strict_peer), 0);
}

#[test]
fn strict_shared_blocks_sweep_replaced_one_shot_entries() {
    let (document, root) = one();
    document
        .edit(&EverythingMatters, |edit| {
            for px in 0..320 {
                let value = format!("{px}px");
                edit.replace_inline_style(
                    root,
                    [InlineStyle::Declaration("padding-top", &value, false)],
                )
                .unwrap();
            }
        })
        .expect("not poisoned");
    let cached = document.store().shared_blocks_len();
    assert!(
        cached < 128,
        "sweeping one-shot strict blocks should keep cache bounded, got {cached}"
    );
}

#[test]
fn inline_style_generation_and_dirty_queue_track_only_effective_inline_writes() {
    use crate::arena::DirtyInlineStyles;

    let (mut document, root) = one();
    let child = document.append(root, NodeKind::Element, ElementName::new("box"));
    assert_eq!(document.store().inline_style_generation(), 0);
    assert_eq!(
        document.store_mut().take_dirty_inline_styles(),
        DirtyInlineStyles::Nodes(Vec::new())
    );

    // Non-inline DOM mutations must not bump inline_style_generation.
    document
        .edit(&EverythingMatters, |edit| {
            edit.set_classes(child, &[zgui_interned::ClassName::new("row")]);
        })
        .expect("not poisoned");
    assert_eq!(document.store().inline_style_generation(), 0);

    // Inline style writes bump generation and queue the written node key.
    let child_key = document.store().key_of(child);
    document
        .edit(&EverythingMatters, |edit| {
            edit.replace_inline_style(child, [InlineStyle::Declaration("width", "50%", false)])
                .unwrap();
        })
        .expect("not poisoned");
    let gen_after_first = document.store().inline_style_generation();
    assert_eq!(gen_after_first, 1);
    assert_eq!(
        document.store_mut().take_dirty_inline_styles(),
        DirtyInlineStyles::Nodes(vec![child_key])
    );

    // Re-applying the identical shared block must not bump generation or enqueue work.
    document
        .edit(&EverythingMatters, |edit| {
            edit.replace_inline_style(child, [InlineStyle::Declaration("width", "50%", false)])
                .unwrap();
        })
        .expect("not poisoned");
    assert_eq!(document.store().inline_style_generation(), gen_after_first);
    assert_eq!(
        document.store_mut().take_dirty_inline_styles(),
        DirtyInlineStyles::Nodes(Vec::new())
    );

    // In-place property mutation queues the node; removing a property does not.
    document
        .edit(&EverythingMatters, |edit| {
            assert!(edit.set_style_property(child, "color", Some("red")));
            assert!(edit.set_style_property(child, "color", None));
        })
        .expect("not poisoned");
    assert_eq!(document.store().inline_style_generation(), gen_after_first + 1);
    assert_eq!(
        document.store_mut().take_dirty_inline_styles(),
        DirtyInlineStyles::Nodes(vec![child_key])
    );

    // Exceeding the dirty queue bound transitions to Overflow and resets cleanly on drain.
    document
        .edit(&EverythingMatters, |edit| {
            for px in 0..2060 {
                let value = format!("{px}px");
                assert!(edit.set_style_property(child, "padding-top", Some(&value)));
            }
        })
        .expect("not poisoned");
    assert_eq!(
        document.store_mut().take_dirty_inline_styles(),
        DirtyInlineStyles::Overflow
    );
    assert_eq!(
        document.store_mut().take_dirty_inline_styles(),
        DirtyInlineStyles::Nodes(Vec::new())
    );
}
