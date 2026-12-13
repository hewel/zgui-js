// The registry owns its record through a WeakMap, so polling for cleanup
// retains neither the registry nor its targets or unregister tokens.
(() => {
  "use strict";
  const apply = Reflect.apply;
  delete globalThis.print;
  delete globalThis.__ibex_now_ms;
  const define = Object.defineProperty;
  const WeakRefCtor = WeakRef;
  // Capture the intrinsics before guest code can replace them. Each call uses
  // Reflect.apply with the corresponding weak reference, map or set as receiver.
  const deref = Reflect.get(WeakRefCtor.prototype, "deref");
  const get = Reflect.get(WeakMap.prototype, "get");
  const set = Reflect.get(WeakMap.prototype, "set");
  const add = Reflect.get(Set.prototype, "add");
  const remove = Reflect.get(Set.prototype, "delete");
  const forEach = Reflect.get(Set.prototype, "forEach");
  const size = Reflect.get(Object.getOwnPropertyDescriptor(Set.prototype, "size"), "get");
  const TypeErrorCtor = TypeError;
  const records = new WeakMap();
  const active = new Set();
  const read = registry => {
    const record = apply(get, records, [registry]);
    if (!record) throw new TypeErrorCtor("Invalid FinalizationRegistry receiver");
    return record;
  };
  class FinalizationRegistry {
    constructor(callback) {
      if (typeof callback !== "function")
        throw new TypeErrorCtor("cleanup callback must be callable");
      apply(set, records, [this, { callback, cells: new Set(), reference: new WeakRefCtor(this) }]);
    }
    register(target, held) {
      const token = arguments[2];
      const record = read(this);
      if (target === held) throw new TypeErrorCtor("target and holdings must differ");
      const targetRef = new WeakRefCtor(target);
      const tokenRef = token === undefined ? undefined : new WeakRefCtor(token);
      apply(add, record.cells, [{ target: targetRef, held, token: tokenRef }]);
      apply(add, active, [record.reference]);
    }
    unregister(token) {
      const record = read(this);
      new WeakRefCtor(token); // Validate objects and non-registered symbols alike.
      let removed = false;
      apply(forEach, record.cells, [
        cell => {
          if (cell.token !== undefined && apply(deref, cell.token, []) === token) {
            apply(remove, record.cells, [cell]);
            removed = true;
          }
        },
      ]);
      if (apply(size, record.cells, []) === 0) apply(remove, active, [record.reference]);
      return removed;
    }
  }
  define(FinalizationRegistry.prototype, Symbol.toStringTag, {
    value: "FinalizationRegistry",
    configurable: true,
  });
  define(globalThis, "FinalizationRegistry", {
    value: FinalizationRegistry,
    writable: true,
    configurable: true,
  });
  return () => {
    let ready;
    let callback;
    apply(forEach, active, [
      reference => {
        if (ready !== undefined) return;
        const registry = apply(deref, reference, []);
        if (registry === undefined) {
          apply(remove, active, [reference]);
          return;
        }
        const record = read(registry);
        apply(forEach, record.cells, [
          cell => {
            if (ready === undefined && apply(deref, cell.target, []) === undefined) {
              ready = cell;
              callback = record.callback;
              apply(remove, record.cells, [cell]);
            }
          },
        ]);
        if (apply(size, record.cells, []) === 0) apply(remove, active, [reference]);
      },
    ]);
    if (ready === undefined) return false;
    apply(callback, undefined, [ready.held]);
    return true;
  };
})();
