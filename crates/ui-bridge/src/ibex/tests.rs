use std::{cell::RefCell, rc::Rc};

use serde_json::{Value, json};
use zgui::view::{DomHandle, HostHandle, stub::StubHost};
use zgui_dom::Document;
use zgui_view_dom::DocumentDom;

use super::Port;
use crate::{BridgeGroup, HostPort, UiBridge, registry::NodeRegistry};

#[test]
fn reinserted_nodes_keep_identity_but_reclaimed_ids_never_rebind() {
    let dom = Rc::new(DocumentDom::new(Rc::new(RefCell::new(Document::new()))));
    let bridge = UiBridge::new(
        NodeRegistry::new(DomHandle::from_rc(dom.clone()), dom.root_node(), 1, 1, 16),
        HostHandle::new(StubHost::default()),
        HostPort::queued(),
    );
    let group = Rc::new(BridgeGroup::new());
    group.add(&bridge);
    let port = Port::new(bridge, Rc::new(|_, _| panic!("unexpected event dispatch")));
    let call = |args: Value| port.call(args.as_array().unwrap());
    assert!(call(json!(["createElement", "control"])).is_err());
    let node = group
        .run((), |_| {
            let node = call(json!(["createElement", "control"]))?;
            call(json!(["insertNode", 0, node]))?;
            call(json!(["setProperty", node, "onClick", 1]))?;
            call(json!(["removeNode", 0, node]))?;
            call(json!(["insertNode", 0, node]))?;
            call(json!(["getFirstChild", 0]))
        })
        .unwrap();
    assert!(port.retire().is_empty());
    assert_eq!(dom.handler_count(), 1);
    group.run((), |_| call(json!(["clearRoot", 0]))).unwrap();
    assert_eq!(port.retire(), [node.as_u64().unwrap() as u32]);
    assert_eq!(dom.handler_count(), 0);
    group
        .run((), |_| {
            let next = call(json!(["createElement", "control"]))?;
            assert_ne!(next, node);
            assert!(call(json!(["setProperty", node, "onClick", 2])).is_err());
            call(json!(["setProperty", next, "onClick", 3]))
        })
        .unwrap();
    drop(port);
    assert_eq!(dom.handler_count(), 0);
}
