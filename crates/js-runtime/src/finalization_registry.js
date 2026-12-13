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
  const SetCtor = Set;
  const values = Reflect.get(Set.prototype, "values");
  const next = Reflect.get(Object.getPrototypeOf(new Set().values()), "next");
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
      apply(set, records, [
        this,
        { callback, cells: new SetCtor(), reference: new WeakRefCtor(this), cursor: undefined },
      ]);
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
  const DONE = 0;
  const RAN_CALLBACK = 1;
  const MORE_SCAN_WORK = 2;
  const SCAN_BUDGET = 256;
  // Never hold a registry or its cells across jobs outside the weak map.
  let registries;
  let reference;
  return () => {
    if (registries === undefined) registries = apply(values, active, []);
    let remaining = SCAN_BUDGET;
    while (remaining > 0) {
      if (reference === undefined) {
        const item = apply(next, registries, []);
        if (item.done) {
          registries = undefined;
          return DONE;
        }
        reference = item.value;
      }
      const registry = apply(deref, reference, []);
      if (registry === undefined) {
        apply(remove, active, [reference]);
        reference = undefined;
        remaining--;
        continue;
      }
      const record = read(registry);
      if (record.cursor === undefined) record.cursor = apply(values, record.cells, []);
      while (remaining > 0) {
        remaining--;
        const item = apply(next, record.cursor, []);
        if (item.done) {
          record.cursor = undefined;
          reference = undefined;
          break;
        }
        const cell = item.value;
        if (apply(deref, cell.target, []) !== undefined) continue;
        apply(remove, record.cells, [cell]);
        if (apply(size, record.cells, []) === 0) {
          apply(remove, active, [reference]);
          record.cursor = undefined;
          reference = undefined;
        }
        apply(record.callback, undefined, [cell.held]);
        return RAN_CALLBACK;
      }
    }
    return MORE_SCAN_WORK;
  };
})();
