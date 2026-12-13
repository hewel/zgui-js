Object(function installTextGlobals(encodeUtf8, createDecoder, decodeUtf8, transferToImmutable) {
  const transfers = {
    transferToImmutable() {
      return transferToImmutable(this, arguments[0]);
    },
  };
  Object.defineProperty(ArrayBuffer.prototype, "transferToImmutable", {
    ...Object.getOwnPropertyDescriptor(transfers, "transferToImmutable"),
    enumerable: false,
  });
  const charCodeAt = Function.call.bind(
    Object.getOwnPropertyDescriptor(String.prototype, "charCodeAt").value,
  );
  const Uint8 = Uint8Array;
  const isView = ArrayBuffer.isView.bind(ArrayBuffer);
  const getter = (prototype, key) => {
    const get = Reflect.get(Object.getOwnPropertyDescriptor(prototype, key) ?? {}, "get");
    return get && Function.call.bind(get);
  };
  const typed = Object.getPrototypeOf(Uint8.prototype);
  const typedTag = getter(typed, Symbol.toStringTag);
  const typedLength = getter(typed, "length");
  const typedBuffer = getter(typed, "buffer");
  const typedOffset = getter(typed, "byteOffset");
  const typedBytes = getter(typed, "byteLength");
  const viewBuffer = getter(DataView.prototype, "buffer");
  const viewOffset = getter(DataView.prototype, "byteOffset");
  const viewBytes = getter(DataView.prototype, "byteLength");
  const detached = getter(ArrayBuffer.prototype, "detached");
  const resizable = getter(ArrayBuffer.prototype, "resizable");
  const bufferBytes = getter(ArrayBuffer.prototype, "byteLength");
  const sharedBytes =
    typeof SharedArrayBuffer === "undefined"
      ? undefined
      : getter(SharedArrayBuffer.prototype, "byteLength");
  const growable =
    typeof SharedArrayBuffer === "undefined"
      ? undefined
      : getter(SharedArrayBuffer.prototype, "growable");
  const empty = new Uint8(0);

  function asBytes(input) {
    if (input === undefined) return empty;
    if (isView(input)) {
      const tag = typedTag(input);
      const isTyped = tag !== undefined;
      const buffer = (isTyped ? typedBuffer : viewBuffer)(input);
      requireFixedBuffer(buffer);
      if (isDetached(buffer)) return empty;
      if (tag === "Uint8Array") return input;
      const offset = (isTyped ? typedOffset : viewOffset)(input);
      const length = (isTyped ? typedBytes : viewBytes)(input);
      return new Uint8(buffer, offset, length);
    }
    let length;
    try {
      length = bufferBytes(input);
    } catch {
      length = sharedBytes?.(input);
    }
    if (length === undefined) throw new TypeError("Expected a buffer source");
    requireFixedBuffer(input);
    return isDetached(input) ? empty : new Uint8(input, 0, length);
  }

  function isDetached(buffer) {
    if (!detached) return false;
    try {
      return detached(buffer);
    } catch {
      return false;
    } // SharedArrayBuffer
  }

  function requireFixedBuffer(buffer) {
    let dynamic;
    try {
      dynamic = resizable?.(buffer);
    } catch {
      dynamic = growable?.(buffer);
    }
    if (dynamic) throw new TypeError("Expected a fixed-length buffer");
  }

  function dictionary(options) {
    if (options != null && typeof options !== "object" && typeof options !== "function") {
      throw new TypeError("Expected an options object");
    }
    return options;
  }

  class TextEncoder {
    #brand;
    get encoding() {
      return this.#brand ?? "utf-8";
    }
    encode(input = "") {
      if (!(#brand in this)) throw new TypeError("Invalid TextEncoder receiver");
      return encodeUtf8(`${input}`);
    }
    encodeInto(source, destination) {
      if (!(#brand in this)) throw new TypeError("Invalid TextEncoder receiver");
      if (arguments.length < 2) throw new TypeError("Expected source and destination");
      source = `${source}`;
      if (typedTag(destination) !== "Uint8Array") throw new TypeError("Expected Uint8Array");
      requireFixedBuffer(typedBuffer(destination));
      const capacity = typedLength(destination);
      let read = 0;
      let written = 0;
      while (read < source.length && written < capacity) {
        let scalar = charCodeAt(source, read);
        let width = 1;
        if (scalar >= 0xd800 && scalar <= 0xdfff) {
          const next = charCodeAt(source, read + 1);
          if (scalar <= 0xdbff && next >= 0xdc00 && next <= 0xdfff) {
            scalar = 0x10000 + ((scalar - 0xd800) << 10) + (next - 0xdc00);
            width = 2;
          } else {
            scalar = 0xfffd;
          }
        }
        const bytes = scalar < 0x80 ? 1 : scalar < 0x800 ? 2 : scalar < 0x10000 ? 3 : 4;
        if (written + bytes > capacity) break;
        if (bytes === 1) {
          destination[written++] = scalar;
        } else {
          const prefix = bytes === 2 ? 0xc0 : bytes === 3 ? 0xe0 : 0xf0;
          destination[written++] = prefix | (scalar >> (6 * (bytes - 1)));
          for (let shift = 6 * (bytes - 2); shift >= 0; shift -= 6) {
            destination[written++] = 0x80 | ((scalar >> shift) & 0x3f);
          }
        }
        read += width;
      }
      return { read, written };
    }
  }

  class TextDecoder {
    #fatal;
    #ignoreBOM;
    #native;

    constructor(label = "utf-8", options) {
      label = `${label}`.replace(/^[\t\n\f\r ]+|[\t\n\f\r ]+$/g, "").toLowerCase();
      options = dictionary(options);
      const fatal = !!options?.fatal;
      const ignoreBOM = !!options?.ignoreBOM;
      if (
        ![
          "utf-8",
          "utf8",
          "unicode-1-1-utf-8",
          "unicode11utf8",
          "unicode20utf8",
          "x-unicode20utf8",
        ].includes(label)
      ) {
        throw new RangeError("Unsupported text encoding");
      }
      this.#fatal = fatal;
      this.#ignoreBOM = ignoreBOM;
      this.#native = createDecoder(fatal, ignoreBOM);
    }
    get encoding() {
      if (!(#native in this)) throw new TypeError("Invalid TextDecoder receiver");
      return "utf-8";
    }
    get fatal() {
      if (!(#native in this)) throw new TypeError("Invalid TextDecoder receiver");
      return this.#fatal;
    }
    get ignoreBOM() {
      if (!(#native in this)) throw new TypeError("Invalid TextDecoder receiver");
      return this.#ignoreBOM;
    }
    decode() {
      if (!(#native in this)) throw new TypeError("Invalid TextDecoder receiver");
      const bytes = asBytes(arguments[0]);
      const stream = !!dictionary(arguments[1])?.stream;
      return decodeUtf8(this.#native, bytes, stream);
    }
  }

  for (const constructor of [TextEncoder, TextDecoder]) {
    for (const key of Object.getOwnPropertyNames(constructor.prototype)) {
      if (key !== "constructor")
        Object.defineProperty(constructor.prototype, key, { enumerable: true });
    }
    Object.defineProperty(constructor.prototype, Symbol.toStringTag, {
      value: constructor.name,
      configurable: true,
    });
    Object.defineProperty(globalThis, constructor.name, {
      value: constructor,
      writable: true,
      configurable: true,
    });
  }
});
