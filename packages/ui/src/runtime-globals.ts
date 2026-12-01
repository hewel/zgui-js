/** Host-owned registrations, not browser or Node compatibility. */
export {};

declare global {
  const console: {
    log(...values: unknown[]): void;
    info(...values: unknown[]): void;
    warn(...values: unknown[]): void;
    error(...values: unknown[]): void;
    debug(...values: unknown[]): void;
  };
  interface Performance {
    readonly now: () => number;
  }
  const performance: Performance;

  function setTimeout(callback: () => void, delay?: number): number;
  function clearTimeout(handle?: number): void;
  function setInterval(callback: () => void, delay?: number): number;
  function clearInterval(handle?: number): void;
  function requestAnimationFrame(callback: (timestamp: number) => void): number;
  function cancelAnimationFrame(handle: number): void;
  function queueMicrotask(callback: () => void): void;

  class DOMException extends Error {
    constructor(message?: string, name?: string);
    readonly code: number;
    readonly message: string;
    readonly name: string;
    static readonly INDEX_SIZE_ERR: 1;
    static readonly DOMSTRING_SIZE_ERR: 2;
    static readonly HIERARCHY_REQUEST_ERR: 3;
    static readonly WRONG_DOCUMENT_ERR: 4;
    static readonly INVALID_CHARACTER_ERR: 5;
    static readonly NO_DATA_ALLOWED_ERR: 6;
    static readonly NO_MODIFICATION_ALLOWED_ERR: 7;
    static readonly NOT_FOUND_ERR: 8;
    static readonly NOT_SUPPORTED_ERR: 9;
    static readonly INUSE_ATTRIBUTE_ERR: 10;
    static readonly INVALID_STATE_ERR: 11;
    static readonly SYNTAX_ERR: 12;
    static readonly INVALID_MODIFICATION_ERR: 13;
    static readonly NAMESPACE_ERR: 14;
    static readonly INVALID_ACCESS_ERR: 15;
    static readonly VALIDATION_ERR: 16;
    static readonly TYPE_MISMATCH_ERR: 17;
    static readonly SECURITY_ERR: 18;
    static readonly NETWORK_ERR: 19;
    static readonly ABORT_ERR: 20;
    static readonly URL_MISMATCH_ERR: 21;
    static readonly QUOTA_EXCEEDED_ERR: 22;
    static readonly TIMEOUT_ERR: 23;
    static readonly INVALID_NODE_TYPE_ERR: 24;
    static readonly DATA_CLONE_ERR: 25;
    readonly INDEX_SIZE_ERR: 1;
    readonly DOMSTRING_SIZE_ERR: 2;
    readonly HIERARCHY_REQUEST_ERR: 3;
    readonly WRONG_DOCUMENT_ERR: 4;
    readonly INVALID_CHARACTER_ERR: 5;
    readonly NO_DATA_ALLOWED_ERR: 6;
    readonly NO_MODIFICATION_ALLOWED_ERR: 7;
    readonly NOT_FOUND_ERR: 8;
    readonly NOT_SUPPORTED_ERR: 9;
    readonly INUSE_ATTRIBUTE_ERR: 10;
    readonly INVALID_STATE_ERR: 11;
    readonly SYNTAX_ERR: 12;
    readonly INVALID_MODIFICATION_ERR: 13;
    readonly NAMESPACE_ERR: 14;
    readonly INVALID_ACCESS_ERR: 15;
    readonly VALIDATION_ERR: 16;
    readonly TYPE_MISMATCH_ERR: 17;
    readonly SECURITY_ERR: 18;
    readonly NETWORK_ERR: 19;
    readonly ABORT_ERR: 20;
    readonly URL_MISMATCH_ERR: 21;
    readonly QUOTA_EXCEEDED_ERR: 22;
    readonly TIMEOUT_ERR: 23;
    readonly INVALID_NODE_TYPE_ERR: 24;
    readonly DATA_CLONE_ERR: 25;
  }

  interface EventInit {
    readonly bubbles?: boolean | undefined;
    readonly cancelable?: boolean | undefined;
    readonly composed?: boolean | undefined;
  }

  class Event {
    constructor(type: string, eventInitDict?: EventInit);
    readonly bubbles: boolean;
    readonly cancelable: boolean;
    readonly composed: boolean;
    readonly currentTarget: EventTarget | null;
    readonly defaultPrevented: boolean;
    readonly eventPhase: number;
    readonly isTrusted: boolean;
    readonly target: EventTarget | null;
    readonly timeStamp: number;
    readonly type: string;
    composedPath(): EventTarget[];
    preventDefault(): void;
    stopImmediatePropagation(): void;
    stopPropagation(): void;
    static readonly NONE: 0;
    static readonly CAPTURING_PHASE: 1;
    static readonly AT_TARGET: 2;
    static readonly BUBBLING_PHASE: 3;
    readonly NONE: 0;
    readonly CAPTURING_PHASE: 1;
    readonly AT_TARGET: 2;
    readonly BUBBLING_PHASE: 3;
  }

  interface CustomEventInit<T = any> extends EventInit {
    readonly detail?: T | undefined;
  }

  class CustomEvent<T = any> extends Event {
    constructor(type: string, eventInitDict?: CustomEventInit<T>);
    readonly detail: T;
  }

  type EventListener = (evt: Event) => void;

  interface EventListenerObject {
    readonly handleEvent: (object: Event) => void;
  }

  type EventListenerOrEventListenerObject = EventListener | EventListenerObject;

  interface EventListenerOptions {
    readonly capture?: boolean | undefined;
  }

  interface AddEventListenerOptions extends EventListenerOptions {
    readonly once?: boolean | undefined;
    readonly passive?: boolean | undefined;
    readonly signal?: AbortSignal | undefined;
  }

  class EventTarget {
    constructor();
    addEventListener(
      type: string,
      callback: EventListenerOrEventListenerObject | null,
      options?: AddEventListenerOptions | boolean,
    ): void;
    removeEventListener(
      type: string,
      callback: EventListenerOrEventListenerObject | null,
      options?: EventListenerOptions | boolean,
    ): void;
    dispatchEvent(event: Event): boolean;
  }

  class AbortSignal extends EventTarget {
    private constructor();
    static abort(reason?: any): AbortSignal;
    static any(signals: Iterable<AbortSignal>): AbortSignal;
    static timeout(milliseconds: number): AbortSignal;
    readonly aborted: boolean;
    readonly reason: any;
    onabort: ((this: AbortSignal, ev: Event) => any) | null;
    throwIfAborted(): void;
  }

  class AbortController {
    constructor();
    readonly signal: AbortSignal;
    abort(reason?: any): void;
  }

  type CryptoRandomTypedArray =
    | Int8Array
    | Uint8Array
    | Uint8ClampedArray
    | Int16Array
    | Uint16Array
    | Int32Array
    | Uint32Array
    | BigInt64Array
    | BigUint64Array;

  interface Crypto {
    readonly getRandomValues: <T extends CryptoRandomTypedArray>(array: T) => T;
    readonly randomUUID: () => `${string}-${string}-${string}-${string}-${string}`;
  }
  const crypto: Crypto;

  class URL {
    constructor(url: string | URL, base?: string | URL);
    static canParse(url: string | URL, base?: string | URL): boolean;
    static parse(url: string | URL, base?: string | URL): URL | null;
    href: string;
    readonly origin: string;
    protocol: string;
    username: string;
    password: string;
    host: string;
    hostname: string;
    port: string;
    pathname: string;
    search: string;
    hash: string;
    readonly searchParams: URLSearchParams;
    readonly toString: () => string;
    readonly toJSON: () => string;
  }

  class URLSearchParams {
    constructor(
      init?:
        | string
        | URLSearchParams
        | Iterable<readonly [string, string]>
        | Readonly<Record<string, string>>,
    );
    readonly size: number;
    readonly append: (name: string, value: string) => void;
    readonly delete: (name: string, value?: string) => void;
    readonly get: (name: string) => string | null;
    readonly getAll: (name: string) => string[];
    readonly has: (name: string, value?: string) => boolean;
    readonly set: (name: string, value: string) => void;
    readonly sort: () => void;
    readonly entries: () => IterableIterator<[string, string]>;
    readonly keys: () => IterableIterator<string>;
    readonly values: () => IterableIterator<string>;
    readonly [Symbol.iterator]: () => IterableIterator<[string, string]>;
    readonly forEach: (
      callback: (value: string, key: string, parent: URLSearchParams) => void,
      thisArg?: unknown,
    ) => void;
    readonly toString: () => string;
  }

  interface TextEncoderEncodeIntoResult {
    readonly read: number;
    readonly written: number;
  }

  class TextEncoder {
    readonly encoding: "utf-8";
    readonly encode: (input?: string) => Uint8Array<ArrayBuffer>;
    readonly encodeInto: (source: string, destination: Uint8Array) => TextEncoderEncodeIntoResult;
  }

  interface TextDecoderOptions {
    readonly fatal?: boolean | undefined;
    readonly ignoreBOM?: boolean | undefined;
  }

  interface TextDecodeOptions {
    readonly stream?: boolean | undefined;
  }

  class TextDecoder {
    constructor(label?: string, options?: TextDecoderOptions);
    readonly encoding: "utf-8";
    readonly fatal: boolean;
    readonly ignoreBOM: boolean;
    readonly decode: (
      input?: ArrayBufferLike | ArrayBufferView,
      options?: TextDecodeOptions,
    ) => string;
  }
}
