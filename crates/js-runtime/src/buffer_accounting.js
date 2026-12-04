Object(function installBufferAccounting(construct, resize, transfer, claimQuotaError, sampleHeap) {
  "use strict"; // Do not expose the private adapters through caller or stack introspection.

  // Capture intrinsics before application code can replace them. Never return
  // the raw constructors (including via the instance constructor properties).
  const { apply, construct: reflectConstruct, get: reflectGet } = Reflect;
  const { defineProperty, getOwnPropertyDescriptor, getPrototypeOf } = Object;
  const ProxyCtor = Proxy;
  const trunc = Math.trunc;
  const RangeErrorCtor = RangeError;
  const global = globalThis;
  delete global.WebAssembly;
  // Asynchronous Atomics waits aren't part of the host's bounded job policy.
  if (typeof global.Atomics === "object" && global.Atomics !== null) {
    delete global.Atomics.waitAsync;
  }

  const normalize = value => {
    const n = trunc(value);
    return n !== n ? 0 : n;
  };
  const read = (proto, key) => reflectGet(getOwnPropertyDescriptor(proto, key), "get");

  function callWithQuota(fn, receiver, args) {
    try {
      return apply(fn, receiver, args);
    } catch (err) {
      claimQuotaError(err);
      throw err;
    }
  }

  function wrapMethod(owner, key) {
    const raw = getOwnPropertyDescriptor(owner, key)?.value;
    if (!raw) return;
    defineProperty(owner, key, {
      value: new ProxyCtor(raw, {
        __proto__: null,
        apply(target, receiver, args) {
          sampleHeap();
          return callWithQuota(target, receiver, args);
        },
      }),
    });
  }

  function replaceConstructor(name, wrapped, proto) {
    defineProperty(proto, "constructor", { value: wrapped });
    defineProperty(global, name, { value: wrapped });
  }

  function wrap(name, variable, grow) {
    const raw = global[name];
    const proto = raw.prototype;
    const variableLength = read(proto, variable);
    const invoke = (target, length, max) =>
      reflectConstruct(
        raw,
        max === undefined ? [length] : [length, { maxByteLength: max }],
        target,
      );
    const wrapped = new ProxyCtor(raw, {
      __proto__: null, // Inherited Proxy traps would receive the raw constructor.
      construct(_target, args, newTarget) {
        // Do each application-defined coercion once, in V8's order, before
        // reserving. Pass primitives to the raw constructor.
        const len = normalize(args[0]);
        if (len < 0) throw new RangeErrorCtor("Invalid array buffer length");
        const options = args[1];
        const max =
          options !== null && (typeof options === "object" || typeof options === "function")
            ? options.maxByteLength
            : undefined;
        const maxLen = max === undefined ? undefined : normalize(max);
        if (len > maxLen) throw new RangeErrorCtor("Invalid array buffer max length");
        return callWithQuota(construct, undefined, [invoke, newTarget, len, maxLen]);
      },
    });
    replaceConstructor(name, wrapped, proto);

    const rawResize = proto[grow];
    defineProperty(proto, grow, {
      value: {
        [grow](newLength) {
          if (!apply(variableLength, this, [])) return apply(rawResize, this, [newLength]);
          const len = normalize(newLength);
          if (len < 0) return apply(rawResize, this, [len]);
          return resize(rawResize, this, len);
        },
      }[grow],
    });
    return proto;
  }

  const proto = wrap("ArrayBuffer", "resizable", "resize");
  const shared = wrap("SharedArrayBuffer", "growable", "grow");
  for (const buffer of [proto, shared]) {
    wrapMethod(buffer, "slice");
    wrapMethod(buffer, "sliceToImmutable");
  }

  const typed = getPrototypeOf(Uint8Array);
  for (const name of [
    "Int8Array",
    "Uint8Array",
    "Uint8ClampedArray",
    "Int16Array",
    "Uint16Array",
    "Int32Array",
    "Uint32Array",
    "Float16Array",
    "Float32Array",
    "Float64Array",
    "BigInt64Array",
    "BigUint64Array",
  ]) {
    const raw = global[name];
    if (!raw) continue;
    const wrapped = new ProxyCtor(raw, {
      __proto__: null,
      construct(target, args, newTarget) {
        sampleHeap();
        try {
          return reflectConstruct(target, args, newTarget);
        } catch (err) {
          claimQuotaError(err);
          throw err;
        }
      },
    });
    replaceConstructor(name, wrapped, raw.prototype);
  }
  for (const name of ["map", "filter", "slice", "toReversed", "toSorted", "with"]) {
    wrapMethod(typed.prototype, name);
  }
  for (const name of ["from", "of"]) wrapMethod(typed, name);
  for (const name of ["fromBase64", "fromHex"]) wrapMethod(Uint8Array, name);

  const byteLength = read(proto, "byteLength");
  const maxByteLength = read(proto, "maxByteLength");
  const resizable = read(proto, "resizable");
  const detached = read(proto, "detached");
  for (const name of ["transfer", "transferToFixedLength", "transferToImmutable"]) {
    const raw = proto[name];
    if (!raw) continue;
    defineProperty(proto, name, {
      value: {
        [name](...args) {
          const length = args[0];
          if (name !== "transfer" || !apply(resizable, this, [])) {
            return callWithQuota(transfer, undefined, [raw, this, length, false]);
          }
          const len = length === undefined ? apply(byteLength, this, []) : normalize(length);
          const valid =
            !apply(detached, this, []) && len >= 0 && len <= apply(maxByteLength, this, []);
          return callWithQuota(transfer, undefined, [raw, this, len, valid]);
        },
      }[name],
    });
  }
});
