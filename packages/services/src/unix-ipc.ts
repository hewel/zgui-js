import type { FrameStreamHandle } from "@hewel/zgui/frame-stream";
import type {
  HandoffDescriptorSpec,
  HostRequest,
  HostServiceError,
  ImageHandle,
  RawImageDelivery,
  UnixSocket,
} from "./index.js";
import { host, owned } from "./lifecycle.js";

/** Shared binary side-channel and lifecycle callbacks preserved across typed Unix socket wrappers. */
export interface UnixSocketSideChannels {
  /** LF-delimited UTF-8, or length-framed kind 0x00 messages (defaults to `"length"`). */
  readonly framing?: "line" | "length" | undefined;
  /** In length mode, receives kind 0x01 image data, even if the data is valid UTF-8. */
  readonly onBinaryImage?: ((image: ImageHandle) => void) | undefined;
  /** Admit kind 0x02 frame submissions on this length-framed connection. */
  readonly acceptFrameStreams?: boolean | undefined;
  /** Called once per stream; dimensions are read from the current frame. */
  readonly onFrameStream?: ((stream: FrameStreamHandle) => void) | undefined;
  /** Admit kind 0x04 sealed raw images on this length-framed connection. */
  readonly acceptRawImages?: boolean | undefined;
  /** Release the delivered image handle explicitly when it is no longer needed. */
  readonly onRawImage?: ((delivery: RawImageDelivery) => void) | undefined;
  /** Called on peer EOF or failure, but not on explicit close. */
  readonly onClose?: ((error: HostServiceError | null) => void) | undefined;
}

/** Options for a runtime-validated typed Unix domain socket over kind `0x00` framing. */
export interface TypedUnixSocketOptions<Outbound, Inbound> extends UnixSocketSideChannels {
  /** Serialize an outbound message to UTF-8 text (defaults to `JSON.stringify`). */
  readonly encode?: ((message: Outbound) => string) | undefined;
  /** Validate and decode a parsed JSON payload into `Inbound`, throwing on malformed or incompatible frames. */
  decode(raw: unknown): Inbound;
  /** Receive each validated inbound message. */
  onMessage(message: Inbound): void;
  /** Receive JSON syntax errors or `decode` validation failures without crashing the UI session. */
  onProtocolError(error: Error, rawMessage: string): void;
}

/** A typed Unix domain socket preserving descriptor handoff and binary side channels. */
export interface TypedUnixSocket<Outbound> {
  /** Serialize and queue an outbound message on kind `0x00`. */
  send(message: Outbound): void;
  /** Queue a length-framed `0x03` descriptor handoff (accepts a JSON string or JSON-serializable object). */
  sendDescriptorHandoff(header: unknown, descriptors: readonly HandoffDescriptorSpec[]): void;
  /** Stop callback delivery and close the underlying socket. Idempotent. */
  close(): void;
}

/** Decoded inbound frame classification for multiplexed Unix socket RPC peers. */
export type UnixSocketRpcInbound<Res, Notify = never> =
  | { readonly kind: "reply"; readonly id: number; readonly result: Res }
  | {
      readonly kind: "error";
      readonly id: number;
      readonly message: string;
      readonly code?: string | undefined;
    }
  | { readonly kind: "notification"; readonly value: Notify };

/** Per-call options for `UnixSocketRpc.request`. */
export interface UnixSocketRpcRequestOptions {
  /** Override the default request timeout in milliseconds. */
  readonly timeoutMs?: number | undefined;
}

/** Options for a bounded, multiplexed request/reply RPC client over a Unix domain socket. */
export interface UnixSocketRpcOptions<Req, Res, Notify = never> extends UnixSocketSideChannels {
  /** Maximum number of concurrent in-flight requests (default `128`). */
  readonly maxPending?: number | undefined;
  /** Default per-request timeout in milliseconds (default `10000`). */
  readonly defaultTimeoutMs?: number | undefined;
  /** Encode a request with its monotonically assigned positive integer `id`. */
  encodeRequest(id: number, request: Req): string;
  /** Validate and classify a parsed JSON inbound frame. */
  decodeInbound(raw: unknown): UnixSocketRpcInbound<Res, Notify>;
  /** Receive validated unsolicited peer notifications. */
  readonly onNotification?: ((value: Notify) => void) | undefined;
  /** Receive JSON syntax errors or `decodeInbound` validation failures. */
  readonly onProtocolError?: ((error: Error, rawMessage: string) => void) | undefined;
}

/** Multiplexed request/reply client over a Unix domain socket. */
export interface UnixSocketRpc<Req, Res> {
  /** Send a request and await its matched reply, with timeout, cancellation, and close cleanup. */
  request(payload: Req, options?: UnixSocketRpcRequestOptions): HostRequest<Res>;
  /** Queue an uncorrellated kind `0x00` text payload (for notifications or handshakes). */
  sendRaw(text: string): void;
  /** Queue a length-framed `0x03` descriptor handoff. */
  sendDescriptorHandoff(header: unknown, descriptors: readonly HandoffDescriptorSpec[]): void;
  /** Number of currently pending in-flight requests. */
  pendingCount(): number;
  /** Close the socket, clear all request timers, and reject all pending requests. Idempotent. */
  close(): void;
}

function asError(cause: unknown): Error {
  return cause instanceof Error ? cause : new Error(String(cause));
}

function makeServiceError(code: string, message: string): HostServiceError {
  const err = new Error(message) as Error & { code: string };
  err.code = code;
  return err;
}

function encodeHeader(header: unknown): string {
  return typeof header === "string" ? header : JSON.stringify(header);
}

/**
 * Connect to a manifest-allowed Unix domain socket with runtime inbound validation on kind `0x00`
 * frames while preserving all binary side channels (`onBinaryImage`, `onFrameStream`, `onRawImage`)
 * and descriptor handoff. Closes automatically on Solid owner cleanup.
 */
export function connectTypedUnixSocket<Outbound, Inbound>(
  path: string,
  options: TypedUnixSocketOptions<Outbound, Inbound>,
): TypedUnixSocket<Outbound> {
  const encode = options.encode ?? ((message: Outbound) => JSON.stringify(message));
  let closed = false;
  const rawSocket: UnixSocket = host().connectUnixSocket(path, {
    framing: options.framing ?? "length",
    onBinaryImage: options.onBinaryImage,
    acceptFrameStreams: options.acceptFrameStreams,
    onFrameStream: options.onFrameStream,
    acceptRawImages: options.acceptRawImages,
    onRawImage: options.onRawImage,
    onMessage(text) {
      if (closed) return;
      let decoded: Inbound;
      try {
        decoded = options.decode(JSON.parse(text));
      } catch (cause) {
        options.onProtocolError(asError(cause), text);
        return;
      }
      options.onMessage(decoded);
    },
    onClose(error) {
      closed = true;
      options.onClose?.(error);
    },
  });

  const typed: TypedUnixSocket<Outbound> = {
    send(message) {
      rawSocket.send(encode(message));
    },
    sendDescriptorHandoff(header, descriptors) {
      rawSocket.sendDescriptorHandoff(encodeHeader(header), descriptors);
    },
    close() {
      if (closed) return;
      closed = true;
      rawSocket.close();
    },
  };
  return owned(typed, socket => socket.close());
}

interface PendingRpc<Res> {
  readonly resolve: (value: Res) => void;
  readonly reject: (reason: Error) => void;
  readonly timer: ReturnType<typeof setTimeout>;
}

/**
 * Connect to a manifest-allowed Unix domain socket with bounded multiplexed request/reply
 * correlation, per-request timeouts, cancellation, and deterministic cleanup on peer EOF, explicit
 * `close()`, or Solid owner disposal.
 */
export function createUnixSocketRpc<Req, Res, Notify = never>(
  path: string,
  options: UnixSocketRpcOptions<Req, Res, Notify>,
): UnixSocketRpc<Req, Res> {
  const maxPending = options.maxPending ?? 128;
  if (!Number.isInteger(maxPending) || maxPending < 1) {
    throw new RangeError("createUnixSocketRpc maxPending must be a positive integer");
  }
  const defaultTimeoutMs = options.defaultTimeoutMs ?? 10_000;
  if (
    typeof defaultTimeoutMs !== "number" ||
    !Number.isFinite(defaultTimeoutMs) ||
    defaultTimeoutMs < 0
  ) {
    throw new RangeError(
      "createUnixSocketRpc defaultTimeoutMs must be a finite non-negative number",
    );
  }

  let closed = false;
  let nextId = 1;
  const pending = new Map<number, PendingRpc<Res>>();

  function failAll(reason: HostServiceError): void {
    closed = true;
    if (pending.size === 0) return;
    const entries = Array.from(pending.values());
    pending.clear();
    for (const entry of entries) {
      clearTimeout(entry.timer);
      entry.reject(reason);
    }
  }

  const rawSocket: UnixSocket = host().connectUnixSocket(path, {
    framing: options.framing ?? "length",
    onBinaryImage: options.onBinaryImage,
    acceptFrameStreams: options.acceptFrameStreams,
    onFrameStream: options.onFrameStream,
    acceptRawImages: options.acceptRawImages,
    onRawImage: options.onRawImage,
    onMessage(text) {
      if (closed) return;
      let decoded: UnixSocketRpcInbound<Res, Notify>;
      try {
        decoded = options.decodeInbound(JSON.parse(text));
      } catch (cause) {
        options.onProtocolError?.(asError(cause), text);
        return;
      }
      if (decoded.kind === "notification") {
        options.onNotification?.(decoded.value);
        return;
      }
      const entry = pending.get(decoded.id);
      if (!entry) return;
      pending.delete(decoded.id);
      clearTimeout(entry.timer);
      if (decoded.kind === "reply") {
        entry.resolve(decoded.result);
      } else {
        entry.reject(makeServiceError(decoded.code ?? "E_RPC_ERROR", decoded.message));
      }
    },
    onClose(error) {
      failAll(error ?? makeServiceError("E_CLOSED", "Unix socket closed"));
      options.onClose?.(error);
    },
  });

  function rejectedRequest(error: Error): HostRequest<Res> {
    return {
      promise: Promise.reject(error),
      cancel() {},
    };
  }

  const client: UnixSocketRpc<Req, Res> = {
    request(payload, requestOptions) {
      if (closed) {
        return rejectedRequest(makeServiceError("E_CLOSED", "Unix socket RPC client is closed"));
      }
      if (pending.size >= maxPending) {
        return rejectedRequest(
          makeServiceError("E_RPC_LIMIT", `Unix socket RPC pending limit (${maxPending}) reached`),
        );
      }
      const timeoutMs = requestOptions?.timeoutMs ?? defaultTimeoutMs;
      if (typeof timeoutMs !== "number" || !Number.isFinite(timeoutMs) || timeoutMs < 0) {
        return rejectedRequest(
          new RangeError("RPC request timeoutMs must be a finite non-negative number"),
        );
      }
      const id = nextId++;
      let wire: string;
      try {
        wire = options.encodeRequest(id, payload);
      } catch (cause) {
        return rejectedRequest(asError(cause));
      }

      let resolve!: (value: Res) => void;
      let reject!: (reason: Error) => void;
      const promise = new Promise<Res>((res, rej) => {
        resolve = res;
        reject = rej;
      });

      const timer = setTimeout(() => {
        const entry = pending.get(id);
        if (!entry) return;
        pending.delete(id);
        entry.reject(
          makeServiceError(
            "E_TIMEOUT",
            `Unix socket RPC request ${id} timed out after ${timeoutMs} ms`,
          ),
        );
      }, timeoutMs);

      pending.set(id, { resolve, reject, timer });

      try {
        rawSocket.send(wire);
      } catch (cause) {
        pending.delete(id);
        clearTimeout(timer);
        reject(asError(cause));
      }

      return {
        promise,
        cancel() {
          const entry = pending.get(id);
          if (!entry) return;
          pending.delete(id);
          clearTimeout(entry.timer);
          entry.reject(makeServiceError("Cancelled", "Unix socket RPC request cancelled"));
        },
      };
    },
    sendRaw(text) {
      if (closed) {
        throw makeServiceError("E_CLOSED", "Unix socket RPC client is closed");
      }
      rawSocket.send(text);
    },
    sendDescriptorHandoff(header, descriptors) {
      if (closed) {
        throw makeServiceError("E_CLOSED", "Unix socket RPC client is closed");
      }
      rawSocket.sendDescriptorHandoff(encodeHeader(header), descriptors);
    },
    pendingCount() {
      return pending.size;
    },
    close() {
      if (closed) return;
      failAll(makeServiceError("E_CLOSED", "Unix socket RPC client closed"));
      rawSocket.close();
    },
  };

  return owned(client, rpc => rpc.close());
}
