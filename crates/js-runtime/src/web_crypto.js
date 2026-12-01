Object(function installCryptoGlobal(DOMExceptionCtor, fillRandomBytes, randomUuid) {
  const TypeErrorCtor = TypeError;
  const Uint8 = Uint8Array;
  const isView = ArrayBuffer.isView.bind(ArrayBuffer);
  const getter = (prototype, key) => {
    const get = Reflect.get(Object.getOwnPropertyDescriptor(prototype, key) ?? {}, "get");
    return get && Function.call.bind(get);
  };
  const method = (prototype, key) =>
    Function.call.bind(Reflect.get(Object.getOwnPropertyDescriptor(prototype, key) ?? {}, "value"));
  const typedProto = Object.getPrototypeOf(Uint8.prototype);
  const typedTag = getter(typedProto, Symbol.toStringTag);
  const typedBuffer = getter(typedProto, "buffer");
  const typedOffset = getter(typedProto, "byteOffset");
  const typedBytes = getter(typedProto, "byteLength");
  const bufferBytes = getter(ArrayBuffer.prototype, "byteLength");
  const detached = getter(ArrayBuffer.prototype, "detached");
  const resizable = getter(ArrayBuffer.prototype, "resizable");
  const allowedTags = new Set([
    "Int8Array",
    "Uint8Array",
    "Uint8ClampedArray",
    "Int16Array",
    "Uint16Array",
    "Int32Array",
    "Uint32Array",
    "BigInt64Array",
    "BigUint64Array",
  ]);
  const hasTag = method(Set.prototype, "has");

  function getRandomValues(array) {
    if (arguments.length < 1 || !isView(array)) {
      throw new TypeErrorCtor("crypto.getRandomValues requires a TypedArray view");
    }
    const tag = typedTag(array);
    if (typeof tag !== "string" || !hasTag(allowedTags, tag)) {
      const label = typeof tag === "string" ? tag : "DataView";
      throw new DOMExceptionCtor(
        `crypto.getRandomValues does not accept ${label}`,
        "TypeMismatchError",
      );
    }
    const buffer = typedBuffer(array);
    try {
      bufferBytes(buffer);
    } catch {
      throw new TypeErrorCtor(
        "crypto.getRandomValues does not accept SharedArrayBuffer-backed views",
      );
    }
    if (detached && detached(buffer)) {
      throw new TypeErrorCtor("crypto.getRandomValues cannot write to a detached ArrayBuffer");
    }
    if (resizable && resizable(buffer)) {
      throw new TypeErrorCtor("crypto.getRandomValues does not accept resizable ArrayBuffer views");
    }
    const byteLength = typedBytes(array);
    if (byteLength > 65536) {
      throw new DOMExceptionCtor(
        "crypto.getRandomValues byteLength exceeds 65536 bytes",
        "QuotaExceededError",
      );
    }
    if (byteLength > 0) {
      fillRandomBytes(new Uint8(buffer, typedOffset(array), byteLength));
    }
    return array;
  }

  function randomUUID() {
    return randomUuid();
  }

  const cryptoObj = Object.create(Object.prototype);
  Object.defineProperties(cryptoObj, {
    getRandomValues: {
      value: getRandomValues,
      writable: false,
      enumerable: true,
      configurable: false,
    },
    randomUUID: {
      value: randomUUID,
      writable: false,
      enumerable: true,
      configurable: false,
    },
    [Symbol.toStringTag]: {
      value: "Crypto",
      writable: false,
      enumerable: false,
      configurable: true,
    },
  });
  Object.defineProperty(globalThis, "crypto", {
    value: cryptoObj,
    writable: false,
    enumerable: true,
    configurable: true,
  });
});
