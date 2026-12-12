(() => {
  "use strict";

  // The host removes the transport from the global object before evaluating application code.
  const native = globalThis.__zguiOp;
  const parse = JSON.parse;
  const stringify = JSON.stringify;
  function query(...request) {
    return parse(native(stringify(request)));
  }
  function mutate(...request) {
    native(stringify(request));
  }

  // Ibex WeakMap can lose live keys when growing after deletions. Both directions
  // have exactly the same lifetime: retire() removes each pair together.
  const ids = new Map();
  const nodes = new Map();
  function newNode(id) {
    const node = Object.freeze(Object.create(null));
    nodes.set(id, node);
    ids.set(node, id);
    return node;
  }
  function nodeId(node) {
    const id = ids.get(node);
    if (id === undefined) throw new ReferenceError("Expected a live native node");
    return id;
  }
  function lookup(id) {
    const node = nodes.get(id);
    if (node === undefined) throw new ReferenceError("Unknown native node ID: " + id);
    return node;
  }
  function navigate(op, node) {
    const result = query(op, nodeId(node));
    return result === null ? null : lookup(result);
  }

  const callbacks = new Map();
  const listeners = new Map(); // owner ID -> property name -> callback ID
  let nextCallback = 1;
  function setListener(id, name, fn) {
    let callbackId = null;
    if (fn != null) {
      if (typeof fn !== "function") throw new TypeError(name + " requires a function or null");
      if (nextCallback > 0xffffffff) throw new RangeError("Native callback IDs exhausted");
      callbackId = nextCallback++;
    }
    // A rejected replacement must leave the old callback live on both sides.
    mutate("setProperty", id, name, callbackId);
    let owned = listeners.get(id);
    if (owned !== undefined) callbacks.delete(owned.get(name));
    if (callbackId !== null) {
      if (owned === undefined) listeners.set(id, (owned = new Map()));
      owned.set(name, callbackId);
      callbacks.set(callbackId, fn);
    } else if (owned !== undefined) {
      owned.delete(name);
      if (owned.size === 0) listeners.delete(id);
    }
  }

  function scalar(value) {
    if (value == null) return null;
    if (typeof value === "string" || typeof value === "boolean" || Number.isFinite(value)) {
      return value;
    }
    throw new TypeError("Expected a string, boolean, finite number, or null");
  }
  function propertyValue(name, value) {
    if (value == null) return null;
    switch (name) {
      case "ariaActiveDescendant":
      case "ariaPopupFor":
        return nodeId(value);
      case "ariaLabelledBy":
      case "ariaDescribedBy":
      case "ariaControls":
      case "ariaRadioGroup":
      case "ariaOwns":
        return Array.isArray(value) ? value.map(nodeId) : nodeId(value);
      case "style":
      case "__zguiStyle":
      case "__zguiInvariantStyle": {
        if (typeof value === "string") return value;
        if (typeof value !== "object" || Array.isArray(value)) {
          throw new TypeError("Expected a CSS string or declaration object");
        }
        // JSON objects have no ordering guarantee in Rust. Preserve CSS shorthand/longhand order.
        const entries = Object.entries(value);
        for (const entry of entries) entry[1] = scalar(entry[1]);
        return entries;
      }
      default:
        return scalar(value);
    }
  }

  // The SDK caches parent lookups. Keep its view coherent even for direct bridge mutations
  // and for descendants invalidated together at the end of a turn.
  let epochs;
  let retired = [];
  function topologyChanged() {
    if (epochs !== undefined) epochs[3]++;
  }
  function retire(jsonIds) {
    const batch = parse(jsonIds);
    const reset = epochs !== undefined && retired.length + batch.length > 256;
    for (const id of batch) {
      const node = lookup(id);
      const owned = listeners.get(id);
      if (owned !== undefined) {
        for (const callbackId of owned.values()) callbacks.delete(callbackId);
        listeners.delete(id);
      }
      ids.delete(node);
      nodes.delete(id);
      if (epochs !== undefined && !reset) retired.push(node);
    }
    if (epochs !== undefined && batch.length > 0) {
      if (reset) {
        retired = [];
        epochs[1]++;
      } else {
        epochs[0]++;
      }
    }
  }

  function dispatch(id, jsonPayload) {
    const fn = callbacks.get(id);
    if (fn === undefined) throw new ReferenceError("Unknown native callback ID: " + id);
    const event = parse(jsonPayload);
    event.target = lookup(event.target);
    event.currentTarget = lookup(event.currentTarget);
    const result = {
      preventDefault: false,
      stopPropagation: false,
      stopImmediatePropagation: false,
    };
    let active = true;
    function control(action) {
      if (!active) throw new ReferenceError("Native event dispatch has ended");
      result[action] = true;
    }
    event.preventDefault = () => control("preventDefault");
    event.stopPropagation = () => control("stopPropagation");
    event.stopImmediatePropagation = () => control("stopImmediatePropagation");
    try {
      fn(event);
    } finally {
      active = false;
    }
    return stringify(result);
  }

  const bridge = {
    createElement: tag => newNode(query("createElement", tag)),
    createTextNode: text => newNode(query("createTextNode", text)),
    createPortal: layer => newNode(query("createPortal", layer)),
    replaceText: (node, text) => mutate("replaceText", nodeId(node), text),
    isTextNode: node => query("isTextNode", nodeId(node)),
    setProperty(node, name, value) {
      const id = nodeId(node);
      if (name.startsWith("on")) setListener(id, name, value);
      else mutate("setProperty", id, name, propertyValue(name, value));
    },
    insertNode(parent, node, anchor) {
      mutate("insertNode", nodeId(parent), nodeId(node), anchor == null ? null : nodeId(anchor));
      topologyChanged();
    },
    removeNode(parent, node) {
      mutate("removeNode", nodeId(parent), nodeId(node));
      topologyChanged();
    },
    clearRoot(root) {
      mutate("clearRoot", nodeId(root));
      topologyChanged();
    },
    getParentNode: node => navigate("getParentNode", node),
    getFirstChild: node => navigate("getFirstChild", node),
    getNextSibling: node => navigate("getNextSibling", node),
    enableNodeRetirementTracking() {
      if (epochs === undefined) epochs = new Uint32Array(4);
      return epochs;
    },
    takeRetiredNodes() {
      const batch = retired;
      retired = [];
      return batch;
    },
    installStylesheet(name, css, target) {
      if (target === undefined) mutate("installStylesheet", name, css);
      else mutate("installStylesheet", name, css, nodeId(target));
    },
    removeStylesheet: name => mutate("removeStylesheet", name),
    focus: (node, reveal = false) => mutate("focus", nodeId(node), reveal),
    getTextContent: node => query("getTextContent", nodeId(node)),
    precedes: (first, second) => query("precedes", nodeId(first), nodeId(second)),
    isAnimating: node => query("isAnimating", nodeId(node)),
    getWindowRect: node => query("getWindowRect", nodeId(node)),
    getReducedMotion: () => query("getReducedMotion"),
    getBackgroundBlurMode: () => query("getBackgroundBlurMode"),
    getBackgroundBlurSupported: () => query("getBackgroundBlurSupported"),
    getCapsLock: () => query("getCapsLock"),
  };
  Object.defineProperties(globalThis, {
    __zgui: { value: bridge, configurable: true },
    mountRoot: { value: newNode(0), configurable: true },
    __zguiDispatch: { value: dispatch, configurable: true },
    __zguiRetire: { value: retire, configurable: true },
  });
})();
