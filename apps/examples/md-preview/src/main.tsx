import {
  For,
  Show,
  createEffect,
  createSignal,
  focus,
  getWindowRect,
  observeGeometry,
  renderApp,
  scrollBy,
} from "@hewel/zgui";
import type {
  NativeKeyEvent,
  NativeNode,
  NativePointerDownEvent,
  NativePointerEvent,
} from "@hewel/zgui";
import { createPreview } from "./preview.js";
import type { MarkdownPage, Preview } from "./preview.js";

type Point = NativePointerEvent["position"];

function pagePoint(event: Pick<NativePointerEvent, "position" | "currentTarget">): Point | null {
  // The window-relative page rect already includes the native scroll offset.
  const rect = getWindowRect(event.currentTarget);
  return (
    rect && {
      x: Math.max(0, Math.min(event.position.x - rect.x, rect.width)),
      y: Math.max(0, Math.min(event.position.y - rect.y, rect.height)),
    }
  );
}

function PreviewPage(props: {
  readonly page: MarkdownPage;
  readonly preview: Preview;
  readonly focusScroll: () => void;
}) {
  let drag: { readonly pointerId: string; readonly anchor: Point; focus: Point } | undefined;

  function startDrag(event: NativePointerDownEvent) {
    if (drag || !event.primary || event.button !== "primary") return;
    const anchor = pagePoint(event);
    if (!anchor) return;
    props.focusScroll();
    event.preventDefault();
    event.capturePointer();
    drag = { pointerId: event.pointerId, anchor, focus: anchor };
    props.preview.clearSelection(props.page.generation);
  }

  function moveDrag(event: NativePointerEvent) {
    if (drag?.pointerId !== event.pointerId) return;
    const point = pagePoint(event);
    if (!point || (point.x === drag.focus.x && point.y === drag.focus.y)) return;
    drag.focus = point;
    props.preview.select(props.page.generation, drag.anchor, point);
  }

  function endDrag(event: NativePointerEvent) {
    if (drag?.pointerId !== event.pointerId) return;
    moveDrag(event);
    drag = undefined;
    event.releasePointer();
  }

  function cancelDrag(event: NativePointerEvent) {
    if (drag?.pointerId !== event.pointerId) return;
    drag = undefined;
    props.preview.clearSelection(props.page.generation);
  }

  return (
    <box
      class="md-preview-page"
      testId="md-preview-page"
      style={{ width: `${props.page.width}px`, height: `${props.page.height}px` }}
      onPointerDown={startDrag}
      onPointerMove={moveDrag}
      onPointerUp={endDrag}
      onPointerCancel={cancelDrag}
      onDblClick={event => {
        const point = pagePoint(event);
        if (point) props.preview.select(props.page.generation, point);
      }}
    >
      <For each={props.page.strips}>
        {(strip, index) => (
          <image
            class="md-preview-strip"
            testId={`md-preview-strip-${index()}`}
            src={strip.handle.src}
            style={{ top: `${strip.top}px`, height: `${strip.height}px` }}
          />
        )}
      </For>
      <For each={props.preview.highlights()}>
        {rect => (
          <box
            class="md-preview-selection"
            style={{
              left: `${rect.x}px`,
              top: `${rect.y}px`,
              width: `${rect.width}px`,
              height: `${rect.height}px`,
            }}
          />
        )}
      </For>
    </box>
  );
}

function App() {
  const preview = createPreview();
  const [scroller, setScroller] = createSignal<NativeNode | null>(null);
  // The scrollport fills the viewport and uses an overlay scrollbar. Its content size
  // includes the previous raster's width, so observing that would prevent shrinking.
  observeGeometry(scroller, "viewport", ({ width, scale }) => preview.layout(width, scale));
  createEffect(scroller, node => {
    if (node) focus(node);
  });

  function focusScroll() {
    const node = scroller();
    if (node) focus(node);
  }

  function onKeyDown(event: NativeKeyEvent) {
    if (event.isComposing || event.modifiers.alt || event.modifiers.meta) return;
    if (event.modifiers.control) {
      if (event.keyWithoutModifiers?.toLowerCase() === "c") {
        event.preventDefault();
        if (!event.repeat) preview.copySelection();
      }
      return;
    }
    if (event.key !== "PageUp" && event.key !== "PageDown") return;
    const height = getWindowRect(event.currentTarget)?.height;
    if (!height) return;
    event.preventDefault();
    scrollBy(event.currentTarget, { top: (event.key === "PageUp" ? -0.9 : 0.9) * height });
  }

  return (
    <box class="md-preview-shell">
      <scroll
        class="md-preview-scroll"
        testId="md-preview-scroll"
        ref={setScroller}
        role="region"
        ariaLabel="Markdown preview"
        ariaKeyShortcuts="Control+C PageUp PageDown"
        tabIndex={0}
        onKeyDown={onKeyDown}
      >
        <Show
          when={preview.error()}
          fallback={
            <Show
              when={preview.page()}
              keyed
              fallback={<text class="md-preview-status">Rendering Markdown…</text>}
            >
              {page => (
                <Show
                  when={page.height > 0}
                  fallback={<text class="md-preview-status">This document is empty.</text>}
                >
                  <PreviewPage page={page} preview={preview} focusScroll={focusScroll} />
                </Show>
              )}
            </Show>
          }
        >
          {message => (
            <text class="md-preview-status md-preview-error" testId="md-preview-error" role="alert">
              {message()}
            </text>
          )}
        </Show>
      </scroll>
      <Show when={preview.copyError()}>
        {message => (
          <text class="md-preview-copy-error" role="alert">
            Could not copy selection: {message()}
          </text>
        )}
      </Show>
    </box>
  );
}

export const hostApiVersion = 1;

export function mount(root: NativeNode): () => void {
  return renderApp(() => <App />, root);
}
