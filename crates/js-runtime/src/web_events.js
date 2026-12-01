Object(function installEventGlobals(scheduleAbortTimeout) {
  const ObjectCtor = Object;
  const ErrorCtor = Error;
  const TypeErrorCtor = TypeError;
  const RangeErrorCtor = RangeError;
  const MapCtor = Map;
  const SetCtor = Set;
  const WeakRefCtor = WeakRef;
  const isFiniteNum = Number.isFinite;
  const trunc = Math.trunc;
  const defineProperty = Object.defineProperty;
  const defineProperties = Object.defineProperties;
  const getOwnPropertyNames = Object.getOwnPropertyNames;
  const reflectApply = Reflect.apply;
  const method = (prototype, key) =>
    Function.call.bind(
      Reflect.get(ObjectCtor.getOwnPropertyDescriptor(prototype, key) ?? {}, "value"),
    );
  const getter = (prototype, key) =>
    Function.call.bind(
      Reflect.get(ObjectCtor.getOwnPropertyDescriptor(prototype, key) ?? {}, "get"),
    );
  const arraySlice = method(Array.prototype, "slice");
  const arrayPush = method(Array.prototype, "push");
  const arraySplice = method(Array.prototype, "splice");
  const arrayIndexOf = method(Array.prototype, "indexOf");
  const mapGet = method(Map.prototype, "get");
  const mapSet = method(Map.prototype, "set");
  const mapDelete = method(Map.prototype, "delete");
  const setAdd = method(Set.prototype, "add");
  const setHas = method(Set.prototype, "has");
  const setDelete = method(Set.prototype, "delete");
  const setClear = method(Set.prototype, "clear");
  const setSize = getter(Set.prototype, "size");
  const weakDeref = method(WeakRef.prototype, "deref");
  const toStringTag = Symbol.toStringTag;
  const iteratorSymbol = Symbol.iterator;

  const requireArgs = (actual, required) => {
    if (actual < required) {
      throw new TypeErrorCtor(`Expected at least ${required} argument(s)`);
    }
  };

  const dictionary = options => {
    if (options != null && typeof options !== "object" && typeof options !== "function") {
      throw new TypeErrorCtor("Expected an options object");
    }
    return options;
  };

  // Reuse QuickJS-NG's intrinsic DOMException if already installed; otherwise install a spec-aligned one.
  let DOMExceptionCtor =
    typeof globalThis.DOMException === "function" ? globalThis.DOMException : null;
  if (DOMExceptionCtor === null) {
    const legacyEntries = [
      [1, "IndexSizeError", "INDEX_SIZE_ERR"],
      [2, "DOMStringSizeError", "DOMSTRING_SIZE_ERR"],
      [3, "HierarchyRequestError", "HIERARCHY_REQUEST_ERR"],
      [4, "WrongDocumentError", "WRONG_DOCUMENT_ERR"],
      [5, "InvalidCharacterError", "INVALID_CHARACTER_ERR"],
      [6, "NoDataAllowedError", "NO_DATA_ALLOWED_ERR"],
      [7, "NoModificationAllowedError", "NO_MODIFICATION_ALLOWED_ERR"],
      [8, "NotFoundError", "NOT_FOUND_ERR"],
      [9, "NotSupportedError", "NOT_SUPPORTED_ERR"],
      [10, "InUseAttributeError", "INUSE_ATTRIBUTE_ERR"],
      [11, "InvalidStateError", "INVALID_STATE_ERR"],
      [12, "SyntaxError", "SYNTAX_ERR"],
      [13, "InvalidModificationError", "INVALID_MODIFICATION_ERR"],
      [14, "NamespaceError", "NAMESPACE_ERR"],
      [15, "InvalidAccessError", "INVALID_ACCESS_ERR"],
      [16, "ValidationError", "VALIDATION_ERR"],
      [17, "TypeMismatchError", "TYPE_MISMATCH_ERR"],
      [18, "SecurityError", "SECURITY_ERR"],
      [19, "NetworkError", "NETWORK_ERR"],
      [20, "AbortError", "ABORT_ERR"],
      [21, "URLMismatchError", "URL_MISMATCH_ERR"],
      [22, "QuotaExceededError", "QUOTA_EXCEEDED_ERR"],
      [23, "TimeoutError", "TIMEOUT_ERR"],
      [24, "InvalidNodeTypeError", "INVALID_NODE_TYPE_ERR"],
      [25, "DataCloneError", "DATA_CLONE_ERR"],
    ];
    const legacyCodes = ObjectCtor.create(null);
    for (let i = 0; i < legacyEntries.length; i++) {
      legacyCodes[legacyEntries[i][1]] = legacyEntries[i][0];
    }

    class DOMException extends ErrorCtor {
      #name;
      #message;

      constructor(message = "", name = "Error") {
        super();
        delete this.message;
        this.#message = `${message}`;
        this.#name = `${name}`;
      }

      get name() {
        if (!(#name in this)) throw new TypeErrorCtor("Invalid DOMException receiver");
        return this.#name;
      }

      get message() {
        if (!(#message in this)) throw new TypeErrorCtor("Invalid DOMException receiver");
        return this.#message;
      }

      get code() {
        if (!(#name in this)) throw new TypeErrorCtor("Invalid DOMException receiver");
        return legacyCodes[this.#name] ?? 0;
      }
    }

    for (let i = 0; i < legacyEntries.length; i++) {
      const desc = {
        value: legacyEntries[i][0],
        writable: false,
        enumerable: true,
        configurable: false,
      };
      defineProperty(DOMException, legacyEntries[i][2], desc);
      defineProperty(DOMException.prototype, legacyEntries[i][2], desc);
    }
    for (const key of getOwnPropertyNames(DOMException.prototype)) {
      if (key !== "constructor") defineProperty(DOMException.prototype, key, { enumerable: true });
    }
    defineProperty(DOMException.prototype, toStringTag, {
      value: "DOMException",
      configurable: true,
    });
    defineProperty(globalThis, "DOMException", {
      value: DOMException,
      writable: true,
      configurable: true,
    });
    DOMExceptionCtor = DOMException;
  }

  const trustedEventToken = Symbol();
  const signalToken = Symbol();

  let isEvent;
  let isEventDispatching;
  let beginEventDispatch;
  let setEventPassive;
  let isEventImmediateStopped;
  let endEventDispatch;

  class Event {
    #type;
    #bubbles;
    #cancelable;
    #composed;
    #defaultPrevented = false;
    #target = null;
    #currentTarget = null;
    #eventPhase = 0;
    #dispatching = false;
    #stopImmediatePropagation = false;
    #inPassiveListener = false;
    #timeStamp = 0;

    static {
      isEvent = value => value != null && typeof value === "object" && #type in value;
      isEventDispatching = event => event.#dispatching;
      beginEventDispatch = (event, target) => {
        event.#dispatching = true;
        event.#stopImmediatePropagation = false;
        event.#inPassiveListener = false;
        event.#target = target;
        event.#currentTarget = target;
        event.#eventPhase = 2;
      };
      setEventPassive = (event, passive) => {
        event.#inPassiveListener = passive;
      };
      isEventImmediateStopped = event => event.#stopImmediatePropagation;
      endEventDispatch = event => {
        event.#dispatching = false;
        event.#inPassiveListener = false;
        event.#currentTarget = null;
        event.#eventPhase = 0;
      };
    }

    constructor(type, eventInitDict) {
      requireArgs(arguments.length, 1);
      const init = dictionary(eventInitDict);
      this.#type = `${type}`;
      this.#bubbles = !!init?.bubbles;
      this.#cancelable = !!init?.cancelable;
      this.#composed = !!init?.composed;
      const trusted = arguments[2] === trustedEventToken;
      defineProperty(this, "isTrusted", {
        get: () => trusted,
        enumerable: true,
        configurable: false,
      });
    }

    get type() {
      if (!(#type in this)) throw new TypeErrorCtor("Invalid Event receiver");
      return this.#type;
    }

    get bubbles() {
      if (!(#bubbles in this)) throw new TypeErrorCtor("Invalid Event receiver");
      return this.#bubbles;
    }

    get cancelable() {
      if (!(#cancelable in this)) throw new TypeErrorCtor("Invalid Event receiver");
      return this.#cancelable;
    }

    get composed() {
      if (!(#composed in this)) throw new TypeErrorCtor("Invalid Event receiver");
      return this.#composed;
    }

    get defaultPrevented() {
      if (!(#defaultPrevented in this)) throw new TypeErrorCtor("Invalid Event receiver");
      return this.#defaultPrevented;
    }

    get target() {
      if (!(#target in this)) throw new TypeErrorCtor("Invalid Event receiver");
      return this.#target;
    }

    get currentTarget() {
      if (!(#currentTarget in this)) throw new TypeErrorCtor("Invalid Event receiver");
      return this.#currentTarget;
    }

    get eventPhase() {
      if (!(#eventPhase in this)) throw new TypeErrorCtor("Invalid Event receiver");
      return this.#eventPhase;
    }

    get timeStamp() {
      if (!(#timeStamp in this)) throw new TypeErrorCtor("Invalid Event receiver");
      return this.#timeStamp;
    }

    composedPath() {
      if (!(#currentTarget in this)) throw new TypeErrorCtor("Invalid Event receiver");
      return this.#currentTarget === null ? [] : [this.#currentTarget];
    }

    preventDefault() {
      if (!(#cancelable in this)) throw new TypeErrorCtor("Invalid Event receiver");
      if (this.#cancelable && !this.#inPassiveListener) {
        this.#defaultPrevented = true;
      }
    }

    stopPropagation() {
      // Standalone EventTarget has no ancestor propagation path; validate receiver only.
      if (!(#type in this)) throw new TypeErrorCtor("Invalid Event receiver");
    }

    stopImmediatePropagation() {
      if (!(#stopImmediatePropagation in this)) throw new TypeErrorCtor("Invalid Event receiver");
      this.#stopImmediatePropagation = true;
    }
  }

  for (const [key, value] of [
    ["NONE", 0],
    ["CAPTURING_PHASE", 1],
    ["AT_TARGET", 2],
    ["BUBBLING_PHASE", 3],
  ]) {
    const desc = { value, writable: false, enumerable: true, configurable: false };
    defineProperty(Event, key, desc);
    defineProperty(Event.prototype, key, desc);
  }

  class CustomEvent extends Event {
    #detail;

    constructor(type, eventInitDict) {
      requireArgs(arguments.length, 1);
      const init = dictionary(eventInitDict);
      super(type, init);
      this.#detail =
        init !== undefined && init !== null && init.detail !== undefined ? init.detail : null;
    }

    get detail() {
      if (!(#detail in this)) throw new TypeErrorCtor("Invalid CustomEvent receiver");
      return this.#detail;
    }
  }

  let isAbortSignal;
  let isAbortSignalAborted;
  let attachSignalAbortAlgorithm;
  let syncAbortPin;
  let hasAbortListeners;
  let removeTargetEntry;

  class EventTarget {
    #listeners = new MapCtor();

    static {
      hasAbortListeners = target => {
        const list = mapGet(target.#listeners, "abort");
        return list !== undefined && list.length > 0;
      };
      removeTargetEntry = (target, type, entry) => {
        const list = mapGet(target.#listeners, type);
        if (!list) return;
        const idx = arrayIndexOf(list, entry);
        if (idx === -1) return;
        entry.removed = true;
        arraySplice(list, idx, 1);
        if (list.length === 0) mapDelete(target.#listeners, type);
        const cleanup = entry.signalCleanup;
        entry.signalCleanup = null;
        if (cleanup) cleanup();
        if (type === "abort" && isAbortSignal(target)) syncAbortPin(target);
      };
    }

    addEventListener(type, callback, options) {
      if (!(#listeners in this)) throw new TypeErrorCtor("Invalid EventTarget receiver");
      requireArgs(arguments.length, 2);
      if (callback === null || callback === undefined) return;
      if (typeof callback !== "function" && typeof callback !== "object") {
        throw new TypeErrorCtor("EventListener must be a function or an object");
      }
      const eventType = `${type}`;
      let capture = false;
      let once = false;
      let passive = false;
      let signal;
      if (options !== undefined && options !== null && typeof options === "object") {
        capture = !!options.capture;
        once = !!options.once;
        passive = !!options.passive;
        signal = options.signal;
      } else {
        capture = !!options;
      }
      if (signal !== undefined) {
        if (!isAbortSignal(signal)) {
          throw new TypeErrorCtor("EventListener options.signal must be an AbortSignal");
        }
        if (isAbortSignalAborted(signal)) return;
      }
      let list = mapGet(this.#listeners, eventType);
      if (list) {
        for (let i = 0; i < list.length; i++) {
          const item = list[i];
          if (item.callback === callback && item.capture === capture) return;
        }
      } else {
        list = [];
        mapSet(this.#listeners, eventType, list);
      }
      const entry = {
        callback,
        capture,
        once,
        passive,
        removed: false,
        signalCleanup: null,
      };
      arrayPush(list, entry);
      if (signal !== undefined) {
        const targetRef = new WeakRefCtor(this);
        const onAbort = () => {
          const target = weakDeref(targetRef);
          if (target !== undefined) removeTargetEntry(target, eventType, entry);
        };
        entry.signalCleanup = attachSignalAbortAlgorithm(signal, onAbort);
      }
      if (eventType === "abort" && isAbortSignal(this)) syncAbortPin(this);
    }

    removeEventListener(type, callback, options) {
      if (!(#listeners in this)) throw new TypeErrorCtor("Invalid EventTarget receiver");
      requireArgs(arguments.length, 2);
      if (callback === null || callback === undefined) return;
      const eventType = `${type}`;
      const capture =
        options !== undefined && options !== null && typeof options === "object"
          ? !!options.capture
          : !!options;
      const list = mapGet(this.#listeners, eventType);
      if (!list) return;
      for (let i = 0; i < list.length; i++) {
        const entry = list[i];
        if (entry.callback === callback && entry.capture === capture) {
          removeTargetEntry(this, eventType, entry);
          return;
        }
      }
    }

    dispatchEvent(event) {
      if (!(#listeners in this)) throw new TypeErrorCtor("Invalid EventTarget receiver");
      requireArgs(arguments.length, 1);
      if (!isEvent(event)) throw new TypeErrorCtor("Expected an Event instance");
      if (isEventDispatching(event)) {
        throw new DOMExceptionCtor("The event is already being dispatched.", "InvalidStateError");
      }
      beginEventDispatch(event, this);
      try {
        const list = mapGet(this.#listeners, event.type);
        const snapshot = list ? arraySlice(list) : [];
        for (let i = 0; i < snapshot.length; i++) {
          const entry = snapshot[i];
          if (entry.removed) continue;
          if (entry.once) removeTargetEntry(this, event.type, entry);
          setEventPassive(event, entry.passive);
          if (typeof entry.callback === "function") {
            reflectApply(entry.callback, this, [event]);
          } else {
            const handleEvent = entry.callback.handleEvent;
            if (typeof handleEvent === "function") {
              reflectApply(handleEvent, entry.callback, [event]);
            }
          }
          if (isEventImmediateStopped(event)) break;
        }
      } finally {
        endEventDispatch(event);
      }
      return !event.defaultPrevented;
    }
  }

  const addEventListenerIntrinsic = method(EventTarget.prototype, "addEventListener");
  const removeEventListenerIntrinsic = method(EventTarget.prototype, "removeEventListener");
  const dispatchEventIntrinsic = method(EventTarget.prototype, "dispatchEvent");

  let signalAbort;
  let createAbortSignal;

  class AbortSignal extends EventTarget {
    #aborted = false;
    #reason = undefined;
    #onabort = null;
    #onabortWrapper = null;
    #dependent = false;
    #sources = null;
    #weakDependents = null;
    #compactThreshold = 16;
    #pinnedDependents = null;
    #abortAlgorithms = null;

    static {
      isAbortSignal = value => value != null && typeof value === "object" && #aborted in value;
      isAbortSignalAborted = signal => signal.#aborted;

      const isObserved = signal =>
        hasAbortListeners(signal) ||
        (signal.#abortAlgorithms !== null && setSize(signal.#abortAlgorithms) > 0);

      syncAbortPin = signal => {
        if (signal.#aborted || signal.#sources === null) return;
        const observed = isObserved(signal);
        for (const source of signal.#sources) {
          if (observed) {
            if (source.#pinnedDependents === null) source.#pinnedDependents = new SetCtor();
            setAdd(source.#pinnedDependents, signal);
          } else if (source.#pinnedDependents !== null) {
            setDelete(source.#pinnedDependents, signal);
          }
        }
      };

      attachSignalAbortAlgorithm = (signal, algorithm) => {
        if (signal.#abortAlgorithms === null) signal.#abortAlgorithms = new SetCtor();
        setAdd(signal.#abortAlgorithms, algorithm);
        syncAbortPin(signal);
        return () => {
          if (signal.#abortAlgorithms !== null) {
            setDelete(signal.#abortAlgorithms, algorithm);
          }
          syncAbortPin(signal);
        };
      };

      const addWeakDependent = (source, dependent) => {
        if (source.#weakDependents === null) source.#weakDependents = [];
        const list = source.#weakDependents;
        if (list.length >= source.#compactThreshold) {
          const live = [];
          for (let i = 0; i < list.length; i++) {
            const ref = list[i];
            const target = weakDeref(ref);
            if (target !== undefined && !target.#aborted) arrayPush(live, ref);
          }
          source.#weakDependents = live;
          source.#compactThreshold = live.length >= 16 ? live.length * 2 : 16;
        }
        arrayPush(source.#weakDependents, new WeakRefCtor(dependent));
      };

      const runAbortStepsAndDispatch = signal => {
        const algorithms = signal.#abortAlgorithms;
        signal.#abortAlgorithms = null;
        if (algorithms !== null) {
          const snapshot = [];
          for (const fn of algorithms) arrayPush(snapshot, fn);
          setClear(algorithms);
          for (let i = 0; i < snapshot.length; i++) {
            snapshot[i]();
          }
        }
        dispatchEventIntrinsic(signal, new Event("abort", undefined, trustedEventToken));
      };

      signalAbort = (signal, reason) => {
        if (signal.#aborted) return;
        const resolved =
          reason === undefined
            ? new DOMExceptionCtor("The operation was aborted.", "AbortError")
            : reason;
        signal.#aborted = true;
        signal.#reason = resolved;

        const dependentsToAbort = [];
        const seen = new SetCtor();
        const weakList = signal.#weakDependents;
        signal.#weakDependents = null;
        if (weakList !== null) {
          for (let i = 0; i < weakList.length; i++) {
            const dep = weakDeref(weakList[i]);
            if (dep !== undefined && !dep.#aborted && !setHas(seen, dep)) {
              setAdd(seen, dep);
              arrayPush(dependentsToAbort, dep);
            }
          }
        }
        if (signal.#pinnedDependents !== null) {
          for (const dep of signal.#pinnedDependents) {
            if (!dep.#aborted && !setHas(seen, dep)) {
              setAdd(seen, dep);
              arrayPush(dependentsToAbort, dep);
            }
          }
          setClear(signal.#pinnedDependents);
          signal.#pinnedDependents = null;
        }

        for (let i = 0; i < dependentsToAbort.length; i++) {
          const dep = dependentsToAbort[i];
          dep.#aborted = true;
          dep.#reason = resolved;
          if (dep.#sources !== null) {
            for (const other of dep.#sources) {
              if (other.#pinnedDependents !== null) {
                setDelete(other.#pinnedDependents, dep);
              }
            }
            setClear(dep.#sources);
            dep.#sources = null;
          }
        }

        runAbortStepsAndDispatch(signal);
        for (let i = 0; i < dependentsToAbort.length; i++) {
          runAbortStepsAndDispatch(dependentsToAbort[i]);
        }
      };

      createAbortSignal = () => new AbortSignal(signalToken);

      AbortSignal.abort = function abort(reason) {
        const signal = new AbortSignal(signalToken);
        signal.#aborted = true;
        signal.#reason =
          reason === undefined
            ? new DOMExceptionCtor("The operation was aborted.", "AbortError")
            : reason;
        return signal;
      };

      AbortSignal.any = function any(signals) {
        requireArgs(arguments.length, 1);
        if (signals == null || typeof signals[iteratorSymbol] !== "function") {
          throw new TypeErrorCtor("AbortSignal.any requires an iterable of AbortSignal instances");
        }
        const collected = [];
        const iter = reflectApply(signals[iteratorSymbol], signals, []);
        for (const item of { [iteratorSymbol]: () => iter }) {
          if (!isAbortSignal(item)) {
            throw new TypeErrorCtor("AbortSignal.any elements must be AbortSignal instances");
          }
          arrayPush(collected, item);
        }
        for (let i = 0; i < collected.length; i++) {
          if (collected[i].#aborted) {
            const aborted = new AbortSignal(signalToken);
            aborted.#aborted = true;
            aborted.#reason = collected[i].#reason;
            return aborted;
          }
        }
        const dependent = new AbortSignal(signalToken);
        dependent.#dependent = true;
        const sources = new SetCtor();
        for (let i = 0; i < collected.length; i++) {
          const item = collected[i];
          if (item.#dependent) {
            if (item.#sources !== null) {
              for (const root of item.#sources) setAdd(sources, root);
            }
          } else {
            setAdd(sources, item);
          }
        }
        if (setSize(sources) > 0) {
          dependent.#sources = sources;
          for (const source of sources) {
            addWeakDependent(source, dependent);
          }
        }
        return dependent;
      };

      AbortSignal.timeout = function timeout(milliseconds) {
        requireArgs(arguments.length, 1);
        const ms = +milliseconds;
        if (!isFiniteNum(ms) || ms < 0 || ms > 0xffffffff) {
          throw new RangeErrorCtor(
            "AbortSignal.timeout delay must be finite non-negative milliseconds within u32 range",
          );
        }
        const signal = new AbortSignal(signalToken);
        const scheduled = scheduleAbortTimeout(() => {
          signalAbort(signal, new DOMExceptionCtor("The operation timed out.", "TimeoutError"));
        }, trunc(ms));
        if (!scheduled) {
          throw new DOMExceptionCtor(
            "AbortSignal.timeout is unsupported in compute workers.",
            "NotSupportedError",
          );
        }
        return signal;
      };
    }

    constructor(token) {
      if (token !== signalToken) throw new TypeErrorCtor("Illegal constructor");
      super();
    }

    get aborted() {
      if (!(#aborted in this)) throw new TypeErrorCtor("Invalid AbortSignal receiver");
      return this.#aborted;
    }

    get reason() {
      if (!(#reason in this)) throw new TypeErrorCtor("Invalid AbortSignal receiver");
      return this.#reason;
    }

    get onabort() {
      if (!(#onabort in this)) throw new TypeErrorCtor("Invalid AbortSignal receiver");
      return this.#onabort;
    }

    set onabort(handler) {
      if (!(#onabort in this)) throw new TypeErrorCtor("Invalid AbortSignal receiver");
      const next = typeof handler === "function" ? handler : null;
      if (next !== null) {
        this.#onabort = next;
        if (this.#onabortWrapper === null) {
          const wrapper = event => {
            const fn = this.#onabort;
            if (fn !== null) reflectApply(fn, this, [event]);
          };
          this.#onabortWrapper = wrapper;
          addEventListenerIntrinsic(this, "abort", wrapper);
        }
      } else {
        this.#onabort = null;
        if (this.#onabortWrapper !== null) {
          const wrapper = this.#onabortWrapper;
          this.#onabortWrapper = null;
          removeEventListenerIntrinsic(this, "abort", wrapper);
        }
      }
    }

    throwIfAborted() {
      if (!(#aborted in this)) throw new TypeErrorCtor("Invalid AbortSignal receiver");
      if (this.#aborted) throw this.#reason;
    }
  }

  class AbortController {
    #signal;

    constructor() {
      this.#signal = createAbortSignal();
    }

    get signal() {
      if (!(#signal in this)) throw new TypeErrorCtor("Invalid AbortController receiver");
      return this.#signal;
    }

    abort(reason) {
      if (!(#signal in this)) throw new TypeErrorCtor("Invalid AbortController receiver");
      signalAbort(this.#signal, reason);
    }
  }

  for (const ctor of [Event, CustomEvent, EventTarget, AbortSignal, AbortController]) {
    for (const key of getOwnPropertyNames(ctor.prototype)) {
      if (key !== "constructor") defineProperty(ctor.prototype, key, { enumerable: true });
    }
    defineProperty(ctor.prototype, toStringTag, {
      value: ctor.name,
      configurable: true,
    });
    defineProperty(globalThis, ctor.name, {
      value: ctor,
      writable: true,
      configurable: true,
    });
  }

  defineProperties(AbortSignal, {
    abort: { enumerable: true },
    any: { enumerable: true },
    timeout: { enumerable: true },
  });

  return DOMExceptionCtor;
});
