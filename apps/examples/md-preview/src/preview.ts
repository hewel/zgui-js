import { createSignal, onCleanup } from "@hewel/zgui";
import type { Accessor } from "@hewel/zgui";
import {
  connectTypedUnixSocket,
  getAuthorizedEndpoint,
  writeClipboardText,
} from "@hewel/zgui-services";
import type {
  HostRequest,
  ImageHandle,
  RawImageDelivery,
  TypedUnixSocket,
} from "@hewel/zgui-services";

type Point = { readonly x: number; readonly y: number };
type Rectangle = Point & { readonly width: number; readonly height: number };
type Layout = { readonly generation: number; readonly width: number; readonly scale: number };
type PageSize = Layout & { readonly height: number };
type Strip = { readonly top: number; readonly height: number; readonly handle: ImageHandle };
export type MarkdownPage = PageSize & { readonly strips: readonly Strip[] };
type PageLoad = PageSize & {
  readonly strips: Strip[];
  readonly pixelWidth: number;
  readonly pixelHeight: number;
  endY: number;
};
type Select = {
  readonly op: "select";
  readonly generation: number;
  readonly seq: number;
  readonly anchor: Point;
  readonly focus?: Point | undefined;
};
type Selection = {
  readonly op: "selection";
  readonly generation: number;
  readonly seq: number;
  readonly text: string;
  readonly rectangles: readonly Rectangle[];
};
type OutboundRequest = Select | (Layout & { readonly op: "layout" });
type Reply =
  | (PageSize & { readonly op: "page" })
  | Selection
  | { readonly op: "ready"; readonly generation: number }
  | { readonly op: "error"; readonly generation: number; readonly message: string };

function isFiniteNumber(value: unknown): value is number {
  return typeof value === "number" && Number.isFinite(value);
}

function decodeRectangle(raw: unknown): Rectangle {
  if (typeof raw !== "object" || raw === null) {
    throw new Error("Invalid selection rectangle in Markdown renderer reply.");
  }
  const rect = raw as Record<string, unknown>;
  if (
    !isFiniteNumber(rect.x) ||
    !isFiniteNumber(rect.y) ||
    !isFiniteNumber(rect.width) ||
    !isFiniteNumber(rect.height)
  ) {
    throw new Error("Invalid selection rectangle coordinates in Markdown renderer reply.");
  }
  return { x: rect.x, y: rect.y, width: rect.width, height: rect.height };
}

function decodeReply(raw: unknown): Reply {
  if (typeof raw !== "object" || raw === null) {
    throw new Error("Markdown renderer reply must be a JSON object.");
  }
  const obj = raw as Record<string, unknown>;
  if (!isFiniteNumber(obj.generation)) {
    throw new Error("Markdown renderer reply is missing a valid generation.");
  }
  switch (obj.op) {
    case "page":
      if (!isFiniteNumber(obj.width) || !isFiniteNumber(obj.height) || !isFiniteNumber(obj.scale)) {
        throw new Error("Markdown renderer page reply is missing numeric dimensions.");
      }
      return {
        op: "page",
        generation: obj.generation,
        width: obj.width,
        height: obj.height,
        scale: obj.scale,
      };
    case "selection":
      if (
        !isFiniteNumber(obj.seq) ||
        typeof obj.text !== "string" ||
        !Array.isArray(obj.rectangles)
      ) {
        throw new Error("Markdown renderer selection reply is malformed.");
      }
      return {
        op: "selection",
        generation: obj.generation,
        seq: obj.seq,
        text: obj.text,
        rectangles: obj.rectangles.map(decodeRectangle),
      };
    case "ready":
      return { op: "ready", generation: obj.generation };
    case "error":
      if (typeof obj.message !== "string") {
        throw new Error("Markdown renderer error reply is missing a message.");
      }
      return { op: "error", generation: obj.generation, message: obj.message };
    default:
      throw new Error(`Unsupported Markdown renderer reply op: ${String(obj.op)}`);
  }
}

export interface Preview {
  readonly page: Accessor<MarkdownPage | undefined>;
  readonly error: Accessor<string | undefined>;
  readonly highlights: Accessor<readonly Rectangle[]>;
  readonly copyError: Accessor<string | undefined>;
  readonly layout: (width: number, scale: number) => void;
  /** With no focus, select the paragraph hit by the anchor. */
  readonly select: (generation: number, anchor: Point, focus?: Point) => void;
  readonly clearSelection: (generation: number) => void;
  readonly copySelection: () => void;
}

function errorMessage(error: unknown) {
  return error instanceof Error ? error.message : String(error);
}

function releasePage(page: MarkdownPage | undefined) {
  if (!page) return;
  for (const strip of page.strips) strip.handle.release();
}

export function createPreview(): Preview {
  const [page, setPage] = createSignal<MarkdownPage>();
  const [error, setError] = createSignal<string>();
  const [highlights, setHighlights] = createSignal<readonly Rectangle[]>([]);
  const [copyError, setCopyError] = createSignal<string>();
  let socket: TypedUnixSocket<OutboundRequest> | undefined;
  let requested: Layout | undefined;
  let rendering: Layout | undefined;
  let loading: PageLoad | undefined;
  let displayed: MarkdownPage | undefined;
  let generation = 0;
  let sequence = 0;
  let wantedSelection: Select | undefined;
  let selecting: number | undefined;
  let selected: Selection | undefined;
  let copyOnReply: number | undefined;
  let clipboardWrite: HostRequest<void> | undefined;

  function discardLoad() {
    releasePage(loading);
    loading = undefined;
  }

  function showPage(next: MarkdownPage | undefined) {
    releasePage(displayed);
    displayed = next;
    setPage(next);
  }

  function fail(message: string) {
    socket?.close();
    socket = undefined;
    discardLoad();
    showPage(undefined);
    clearSelection();
    setError(message);
  }

  function send(request: OutboundRequest) {
    try {
      socket?.send(request);
    } catch (cause) {
      fail(errorMessage(cause));
    }
  }

  function renderLatest() {
    // Let the outstanding reply drain; send only the latest requested viewport next.
    if (!requested || rendering) return;
    rendering = requested;
    setError(undefined);
    send({ op: "layout", ...rendering });
  }

  function layout(width: number, scale: number) {
    if (!socket || !(width > 0 && scale > 0)) return;
    if (requested?.width === width && requested.scale === scale) return;
    requested = { generation: ++generation, width, scale };
    discardLoad();
    clearSelection();
    selecting = undefined;
    renderLatest();
  }

  function isCurrent(id: number) {
    return socket && displayed?.generation === id && requested?.generation === id;
  }

  function clearSelection(id?: number) {
    if (id !== undefined && !isCurrent(id)) return;
    wantedSelection = undefined;
    selected = undefined;
    copyOnReply = undefined;
    setHighlights([]);
    setCopyError(undefined);
  }

  function selectLatest() {
    if (!wantedSelection || selecting !== undefined) return;
    selecting = wantedSelection.seq;
    send(wantedSelection);
  }

  function select(id: number, anchor: Point, focus?: Point) {
    if (!isCurrent(id)) return;
    wantedSelection = { op: "select", generation: id, seq: ++sequence, anchor, focus };
    copyOnReply = undefined;
    selectLatest();
  }

  function copyText(text: string) {
    if (!text) return;
    setCopyError(undefined);
    const previous = clipboardWrite;
    clipboardWrite = undefined;
    previous?.cancel();
    try {
      const write = writeClipboardText(text);
      clipboardWrite = write;
      void write.promise.then(
        () => {
          if (clipboardWrite === write) clipboardWrite = undefined;
        },
        (cause: unknown) => {
          if (clipboardWrite !== write) return;
          clipboardWrite = undefined;
          setCopyError(errorMessage(cause));
        },
      );
    } catch (cause) {
      setCopyError(errorMessage(cause));
    }
  }

  function copySelection() {
    if (!wantedSelection) return;
    if (selected?.seq === wantedSelection.seq) copyText(selected.text);
    else copyOnReply = wantedSelection.seq;
  }

  function acceptSelection(reply: Selection) {
    if (!isCurrent(reply.generation) || reply.seq !== selecting) return;
    selecting = undefined;
    if (wantedSelection?.seq !== reply.seq) {
      selectLatest();
      return;
    }
    selected = reply;
    setHighlights(reply.rectangles);
    if (copyOnReply === reply.seq) {
      copyOnReply = undefined;
      copyText(reply.text);
    }
  }

  function acceptStrip(delivery: RawImageDelivery) {
    if (!loading || delivery.ticket !== String(loading.generation)) {
      delivery.handle.release();
      return;
    }
    const { scale, endY } = loading;
    if (
      delivery.rasterKey !== String(endY) ||
      delivery.width !== loading.pixelWidth ||
      endY + delivery.height > loading.pixelHeight
    ) {
      delivery.handle.release();
      fail("The renderer sent an invalid page strip.");
      return;
    }
    loading.strips.push({
      top: endY / scale,
      height: delivery.height / scale,
      handle: delivery.handle,
    });
    loading.endY += delivery.height;
  }

  function acceptMessage(reply: Reply) {
    try {
      if (reply.op === "selection") {
        acceptSelection(reply);
        return;
      }
      const id = reply.generation;
      if (reply.op === "error" && isCurrent(id)) {
        showPage(undefined);
        clearSelection();
        setError(reply.message);
        return;
      }
      if (rendering?.generation !== id) return;
      const current = requested?.generation === id;
      if (reply.op === "page") {
        if (!current) return;
        if (loading || !(reply.width > 0 && reply.height >= 0 && reply.scale > 0)) {
          throw new Error("The renderer sent an invalid page size.");
        }
        loading = {
          generation: id,
          width: reply.width,
          height: reply.height,
          scale: reply.scale,
          // The renderer rounds outward from f32 device edges, not from the JSON logical sizes.
          pixelWidth: Math.ceil(Math.fround(reply.width * reply.scale)),
          pixelHeight: Math.ceil(Math.fround(reply.height * reply.scale)),
          strips: [],
          endY: 0,
        };
        return;
      }
      rendering = undefined;
      if (!current) {
        renderLatest();
      } else if (reply.op === "error") {
        discardLoad();
        showPage(undefined);
        setError(reply.message);
      } else if (!loading || loading.endY !== loading.pixelHeight) {
        throw new Error("The renderer did not deliver the whole page.");
      } else {
        showPage(loading);
        loading = undefined;
      }
    } catch (cause) {
      fail(errorMessage(cause));
    }
  }

  try {
    const endpoint = getAuthorizedEndpoint("mdPreview");
    if (!endpoint)
      throw new Error("No Markdown renderer socket is bound. Start the Markdown preview launcher.");
    socket = connectTypedUnixSocket<OutboundRequest, Reply>(endpoint, {
      framing: "length",
      acceptRawImages: true,
      decode: decodeReply,
      onMessage: acceptMessage,
      onProtocolError(cause) {
        fail(errorMessage(cause));
      },
      onRawImage: acceptStrip,
      onClose(cause) {
        socket = undefined;
        fail(cause?.message ?? "The Markdown renderer disconnected.");
      },
    });
  } catch (cause) {
    fail(errorMessage(cause));
  }

  onCleanup(() => {
    discardLoad();
    releasePage(displayed);
    const write = clipboardWrite;
    clipboardWrite = undefined;
    write?.cancel();
  });

  return { page, error, highlights, copyError, layout, select, clearSelection, copySelection };
}
