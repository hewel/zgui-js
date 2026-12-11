import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import path from "node:path";
import { after, before, test } from "node:test";
import {
  buildFixtureApp,
  createTempWorkspace,
  getNode,
  pixelAt,
  readPng,
  readTree,
  runScenario,
  writeJson,
} from "./harness.mjs";

const KEYBOARD_CHAR_SOURCE = `
import { Button, TextField, createSignal, renderApp } from "@hewel/zgui";
import type { NativeKeyEvent, NativeNode } from "@hewel/zgui";
export const hostApiVersion = 1;
const pts = (t: string | null) => (t === null ? "none" : Array.from(t, v => v.codePointAt(0)!.toString(16)).join("."));
const desc = (e: NativeKeyEvent) =>
  \`\${pts(e.key)}|\${pts(e.character)}|\${pts(e.keyWithoutModifiers)}|\${Number(e.modifiers.shift)}\${Number(e.modifiers.control)}\${Number(e.modifiers.alt)}\${Number(e.modifiers.meta)}\`;
export function mount(root: NativeNode) {
  return renderApp(() => {
    const [down, setDown] = createSignal(""), [up, setUp] = createSignal("");
    const [clicks, setClicks] = createSignal(0), [events, setEvents] = createSignal(0);
    const [retained, setRetained] = createSignal(""), [authority, setAuthority] = createSignal("");
    let held: NativeKeyEvent | undefined;
    const handlers = {
      onKeyDown(e: NativeKeyEvent) {
        held = e; setDown(desc(e)); setEvents(v => v + 1);
        if (e.character === "x") e.preventDefault();
      },
      onKeyUp(e: NativeKeyEvent) { setUp(desc(e)); },
    };
    const btn = "width: 180px; height: 36px; background-color: #e5e7eb; color: #111827; font-size: 14px";
    return (
      <column style="padding: 20px; gap: 10px; min-height: 100%; background-color: #ffffff; color: #111827; font-size: 14px">
        <Button testId="target" style={btn} {...handlers} onClick={() => setClicks(v => v + 1)}>Target</Button>
        <Button testId="inspect" style={btn} onClick={() => {
          if (!held) return;
          setRetained(desc(held));
          let expired = false;
          try { held.preventDefault(); } catch (err) { expired = err instanceof ReferenceError; }
          setAuthority(expired ? "expired" : "active");
        }}>Inspect</Button>
        <TextField testId="editor" defaultValue="" ariaLabel="Keyboard editor" style="width: 300px; height: 36px" {...handlers} />
        <text testId="down">{down()}</text><text testId="up">{up()}</text>
        <text testId="clicks">{clicks()}</text><text testId="events">{events()}</text>
        <text testId="retained">{retained()}</text><text testId="authority">{authority()}</text>
      </column>
    );
  }, root);
}
`;

const POINTER_BOUNDARIES_SOURCE = `
import { Button, Show, createSignal, renderApp } from "@hewel/zgui";
import type { NativeNode, NativePointerBoundaryEvent } from "@hewel/zgui";
export const hostApiVersion = 1;
export function mount(root: NativeNode) {
  return renderApp(() => {
    const [shown, setShown] = createSignal(true);
    const [counts, setCounts] = createSignal({ rIn: 0, rOut: 0, aIn: 0, aOut: 0, bIn: 0, bOut: 0 });
    const [last, setLast] = createSignal(""), [captured, setCaptured] = createSignal("");
    const [retained, setRetained] = createSignal(""), [authority, setAuthority] = createSignal("");
    let region: NativeNode | undefined, a: NativeNode | undefined, held: NativePointerBoundaryEvent | undefined;
    const rec = (k: keyof ReturnType<typeof counts>, e: NativePointerBoundaryEvent) => {
      setCounts(c => ({ ...c, [k]: c[k] + 1 }));
      held = e;
      setLast(\`\${e.type}|\${e.position.x},\${e.position.y}|\${e.pointerKind}\`);
    };
    return (
      <>
        <box style="position: fixed; inset: 0; background-color: #ffffff" />
        <Button testId="toggle" style="position: fixed; left: 20px; top: 20px; width: 160px; height: 36px; font-size: 14px; background-color: #e5e7eb; color: #111827"
          onClick={() => {
            if (held) {
              setRetained(\`\${held.type}|\${held.position.x},\${held.position.y}\`);
              let expired = false;
              try { held.stopPropagation(); } catch (err) { expired = err instanceof ReferenceError; }
              setAuthority(expired ? "expired" : "active");
            }
            setShown(v => !v);
          }}>Toggle region</Button>
        <Show when={shown()}>
          <box testId="region" ref={n => { region = n; }}
            style="position: fixed; left: 100px; top: 100px; width: 240px; height: 140px; box-sizing: border-box; padding: 10px; display: flex; gap: 10px; background-color: #e5e7eb"
            onPointerEnter={e => rec("rIn", e)} onPointerLeave={e => rec("rOut", e)}
            onPointerEnterCapture={e => { if (e.target === a) setCaptured(\`\${e.phase}|\${e.currentTarget === region}\`); }}>
            <box testId="a" ref={n => { a = n; }} style="width: 90px; height: 60px; flex-shrink: 0; background-color: #0f766e"
              onPointerEnter={e => rec("aIn", e)} onPointerLeave={e => rec("aOut", e)} />
            <box testId="b" style="width: 90px; height: 60px; flex-shrink: 0; background-color: #374151"
              onPointerEnter={e => rec("bIn", e)} onPointerLeave={e => rec("bOut", e)} />
          </box>
        </Show>
        <column style="position: fixed; left: 380px; top: 20px; width: 360px; gap: 8px; font-size: 14px; color: #111827">
          <text testId="region-count">{\`\${counts().rIn}/\${counts().rOut}\`}</text>
          <text testId="a-count">{\`\${counts().aIn}/\${counts().aOut}\`}</text>
          <text testId="b-count">{\`\${counts().bIn}/\${counts().bOut}\`}</text>
          <text testId="last">{last()}</text><text testId="capture">{captured()}</text>
          <text testId="retained">{retained()}</text><text testId="authority">{authority()}</text>
        </column>
      </>
    );
  }, root);
}
`;

const EDITING_SELECTION_SOURCE = `
import { Button, TextArea, createSignal, flush, focus, getSelection, renderApp, selectAll, setSelection } from "@hewel/zgui";
import type { NativeNode } from "@hewel/zgui";
export const hostApiVersion = 1;
export function mount(root: NativeNode) {
  return renderApp(() => {
    const [text, setText] = createSignal("A中🙂B");
    const [lastEventSel, setLastEventSel] = createSignal("none");
    const [polledSel, setPolledSel] = createSignal("none");
    const [editorEl, setEditorEl] = createSignal<NativeNode | null>(null);
    const readNow = () => {
      const s = getSelection(editorEl);
      setPolledSel(s ? \`\${s.start}:\${s.end}:\${text().slice(s.start, s.end)}\` : "null");
    };
    const wrapBold = () => {
      const val = text(), s = getSelection(editorEl) ?? { start: 0, end: 0 };
      const chosen = val.slice(s.start, s.end);
      setText(\`\${val.slice(0, s.start)}**\${chosen}**\${val.slice(s.end)}\`);
      flush();
      setSelection(editorEl, s.start + 2, s.start + 2 + chosen.length);
      readNow();
    };
    return (
      <column style="width: 100%; height: 100%; padding: 12px; gap: 8px">
        <row style="gap: 8px">
          <Button testId="btn-select-cjk-emoji" onClick={() => { setSelection(editorEl, 1, 4); readNow(); }}>Select</Button>
          <Button testId="btn-clamp-surrogate" onClick={() => { setSelection(editorEl, 3); readNow(); }}>Clamp</Button>
          <Button testId="btn-wrap-bold" onClick={wrapBold}>Bold</Button>
          <Button testId="btn-select-all" onClick={() => { const el = editorEl(); if (el) { selectAll(el); focus(el); } readNow(); }}>All</Button>
          <Button testId="btn-read" onClick={readNow}>Read</Button>
        </row>
        <TextArea ref={setEditorEl} testId="editor" style="width: 480px; height: 96px; border: 1px solid #888; padding: 6px"
          value={text()} onInput={e => { setText(e.value); setLastEventSel(\`\${e.selection.start}:\${e.selection.end}\`); }} />
        <text testId="value-out">{text()}</text><text testId="event-sel">{lastEventSel()}</text><text testId="polled-sel">{polledSel()}</text>
      </column>
    );
  }, root);
}
`;

const DOC_SELECTION_SOURCE = `
import { Button, Show, TextField, clearDocumentSelection, createSignal, getDocumentSelection, renderApp } from "@hewel/zgui";
import type { NativeNode } from "@hewel/zgui";
import { readClipboardText } from "@hewel/zgui-services";
export const hostApiVersion = 1;
export function mount(root: NativeNode): () => void {
  return renderApp(() => {
    const [showHeading, setShowHeading] = createSignal(true);
    const [selSummary, setSelSummary] = createSignal("none");
    const [clipText, setClipText] = createSignal("empty");
    const inspect = () => {
      const sel = getDocumentSelection();
      setSelSummary(sel ? JSON.stringify({ anchorOffset: sel.anchor.offset, focusOffset: sel.focus.offset, isCollapsed: sel.isCollapsed, text: sel.text }) : "none");
    };
    const readClip = async () => { setClipText((await readClipboardText().promise) ?? "<null>"); };
    return (
      <column testId="page" style={{ width: "100%", height: "100%", padding: "16px", gap: "10px", backgroundColor: "#ffffff", color: "#111111" }}>
        <row style={{ gap: "6px", flexWrap: "wrap", userSelect: "none" }}>
          <Button testId="btn-inspect" onClick={inspect}>Inspect</Button>
          <Button testId="btn-read-clip" onClick={() => void readClip()}>Clip</Button>
          <Button testId="btn-detach" onClick={() => setShowHeading(false)}>Detach</Button>
          <Button testId="btn-clear" onClick={() => { clearDocumentSelection(); inspect(); }}>Clear</Button>
        </row>
        <text testId="sel-readout" style={{ userSelect: "none", fontSize: "11px" }}>{selSummary()}</text>
        <text testId="clip-readout" style={{ userSelect: "none", fontSize: "11px" }}>{clipText()}</text>
        <column testId="doc-container" documentSelection style={{ width: "100%", padding: "10px", gap: "8px", backgroundColor: "#ffffff", color: "#0066cc" }}>
          <Show when={showHeading()}>
            <text testId="blk-heading" style={{ fontSize: "20px", fontWeight: "700", color: "#0066cc" }}>{"标题🚀Title"}</text>
          </Show>
          <text testId="blk-para" style={{ fontSize: "14px", color: "#0066cc" }}>{"你好世界 alpha beta gamma delta مرحبا end"}</text>
          <text testId="blk-noselect" style={{ userSelect: "none", fontSize: "14px", color: "#888888" }}>{"UNSELECTABLE_BADGE"}</text>
          <TextField testId="blk-field" defaultValue="FIELD_SECRET" style={{ width: "160px", height: "28px" }} />
          <row testId="blk-row" role="row" style={{ gap: "16px" }}>
            <text testId="blk-cell-a" style={{ fontSize: "14px", color: "#0066cc" }}>{"CellA"}</text>
            <text testId="blk-cell-b" style={{ fontSize: "14px", color: "#0066cc" }}>{"CellB🚀"}</text>
          </row>
        </column>
      </column>
    );
  }, root);
}
`;

const DND_SOURCE = `
import { Button, For, TextField, createSignal, focus, onCleanup, renderApp, scrollTo, startInternalDrag, startOutboundDrag } from "@hewel/zgui";
import type { DragHandle, NativeNode } from "@hewel/zgui";
export const hostApiVersion = 1;
export function mount(root: NativeNode) {
  return renderApp(() => {
    const [items, setItems] = createSignal(["Alpha", "Beta", "Gamma"]);
    const [endLog, setEndLog] = createSignal("NONE"), [hoverLog, setHoverLog] = createSignal("NONE"), [dropLog, setDropLog] = createSignal("NONE");
    const [focusedDropLog, setFocusedDropLog] = createSignal("CLEAN"), [rejectedDropLog, setRejectedDropLog] = createSignal("CLEAN");
    const [beforePress, setBeforePress] = createSignal("PENDING"), [duringPress, setDuringPress] = createSignal("PENDING");
    const [outboundEnd, setOutboundEnd] = createSignal("PENDING"), [afterRelease, setAfterRelease] = createSignal("PENDING");
    let scrollerEl: NativeNode | undefined, focusInputEl: NativeNode | undefined, outNode: NativeNode | undefined, outHandle: DragHandle | undefined;
    const openHandles: { close(): void }[] = [];
    onCleanup(() => { for (const h of openHandles) h.close(); });
    const reorder = (from: string, to: string) => {
      if (from === to) return;
      setItems(prev => { const next = prev.filter(x => x !== from); const i = next.indexOf(to); if (i === -1) return prev; next.splice(i + 1, 0, from); return next; });
    };
    const errCode = (err: unknown) => (err instanceof Error && "code" in err ? String(err.code) : "ERR");
    return (
      <column style="width: 100%; height: 100%; padding: 8px; gap: 6px">
        <row style="gap: 8px">
          <TextField testId="other-focus" ref={el => { focusInputEl = el; }} value="focused" onDrop={() => setFocusedDropLog("WRONG_FOCUSED_TARGET")} />
          <Button testId="btn-prep" onClick={() => { if (scrollerEl) scrollTo(scrollerEl, { top: 200, behavior: "instant" }); if (focusInputEl) focus(focusInputEl); }}>Prep</Button>
          <box testId="btn-before" style="height: 28px; padding: 4px; background-color: #262626" onClick={() => {
            if (!outNode) return;
            try { startOutboundDrag(outNode, { items: [{ mime: "text/plain", data: "no-press" }] }); setBeforePress("UNEXPECTED"); }
            catch (err) { setBeforePress(\`DENIED:\${errCode(err)}\`); }
          }}><text>Check Before</text></box>
          <box testId="outbound-source" ref={el => { outNode = el; }} style="height: 28px; padding: 4px; background-color: #243b55"
            onPointerDown={() => {
              if (!outNode) return;
              outHandle = startOutboundDrag(outNode, {
                items: [{ mime: "text/plain", data: "copied-out" }], allowedEffects: ["copy", "move"],
                onEnd(r) { setOutboundEnd(\`accepted=\${String(r.accepted)},effect=\${r.effect},reason=\${r.reason}\`); },
              });
              setDuringPress(\`STARTED:\${outHandle.id}\`);
            }}
            onPointerUp={() => {
              outHandle?.cancel(); outHandle = undefined;
              if (!outNode) return;
              try { startOutboundDrag(outNode, { items: [{ mime: "text/plain", data: "after" }] }); setAfterRelease("UNEXPECTED"); }
              catch (err) { setAfterRelease(\`DENIED:\${errCode(err)}\`); }
            }}><text>Outbound</text></box>
        </row>
        <row style="gap: 8px">
          <column style="width: 160px; gap: 4px">
            <For each={items()}>
              {item => {
                let rowNode: NativeNode | undefined;
                return (
                  <box testId={\`row-\${item}\`} ref={el => { rowNode = el; }} style="height: 28px; padding: 4px; background-color: #262626"
                    onPointerDown={e => {
                      if (!rowNode) return;
                      e.capturePointer();
                      startInternalDrag(rowNode, {
                        types: ["application/x-zgui-row"], payload: { item },
                        onEnd(r) { setEndLog(\`dropped=\${String(r.dropped)},effect=\${r.effect},reason=\${r.reason}\`); },
                      });
                    }}
                    onPointerUp={e => e.releasePointer()} onPointerCancel={e => e.releasePointer()}
                    onDragOver={e => { if (e.source === "internal" && e.types.includes("application/x-zgui-row")) e.accept("move"); }}
                    onDrop={e => {
                      if (e.systemEntries.length !== 0) throw Error("internal drag exposed system entries");
                      const data = e.payload as { item?: string } | undefined;
                      if (e.source === "internal" && data?.item) reorder(data.item, item);
                    }}><text>{item}</text></box>
                );
              }}
            </For>
          </column>
          <column testId="scroller" ref={el => { scrollerEl = el; }} style="width: 220px; height: 110px; overflow-y: scroll; gap: 6px; background-color: #181818">
            <box style="height: 180px; flex-shrink: 0; background-color: #222222"><text>Spacer</text></box>
            <box testId="scrolled-drop-zone" style="height: 48px; flex-shrink: 0; background-color: #1f3328; padding: 6px"
              onDragEnter={e => {
                const leak = "files" in e || "paths" in e || "directories" in e || "systemEntries" in e;
                setHoverLog(\`enter:\${e.source}:\${e.types.join(",")}:n=\${e.fileCount}:leak=\${String(leak)}\`);
                if (e.types.includes("inode/directory")) e.accept("move");
              }}
              onDragOver={e => { if (e.source === "external" && e.types.includes("text/uri-list") && !e.types.includes("inode/directory")) e.accept("copy"); }}
              onDrop={e => {
                if (e.systemEntries.length !== 0) throw Error("drop exposed undeclared system authority");
                const dir = e.directories[0];
                if (dir) {
                  openHandles.push(dir, ...e.files);
                  const esc = dir.readText("outside").promise.then(() => "UNEXPECTED", err => err.code);
                  void Promise.all([dir.readDir().promise, dir.stat().promise, esc]).then(([entries, stat, escaped]) => {
                    setDropLog(\`effect=\${e.effect},files=\${e.files.length},name=\${dir.name},mode=\${dir.mode},dir=\${stat.isDir},entries=\${entries.map(x => x.name).join(",")},escape=\${escaped}\`);
                  });
                  return;
                }
                if (e.source !== "external" || e.files.length === 0) return;
                const file = e.files[0]!;
                openHandles.push(file);
                void file.readText().promise.then(t => setDropLog(\`name=\${file.name},mode=\${file.mode},text=\${t}\`));
              }}><text>Drop Zone</text></box>
            <box testId="reject-drop-zone" style="height: 36px; flex-shrink: 0; background-color: #332020; padding: 6px"
              onDragOver={() => {}} onDrop={() => setRejectedDropLog("UNEXPECTED_DROP")}><text>Reject</text></box>
          </column>
        </row>
        <text testId="order-log">{items().join(",")}</text><text testId="end-log">{endLog()}</text>
        <text testId="hover-log">{hoverLog()}</text><text testId="drop-log">{dropLog()}</text>
        <text testId="focused-drop-log">{focusedDropLog()}</text><text testId="rejected-drop-log">{rejectedDropLog()}</text>
        <text testId="before-press">{beforePress()}</text><text testId="during-press">{duringPress()}</text>
        <text testId="outbound-end">{outboundEnd()}</text><text testId="after-release">{afterRelease()}</text>
      </column>
    );
  }, root);
}
`;

const VLIST_GRID_IMPERATIVE_SOURCE = `
import { Button, VirtualGrid, VirtualList, createSignal, mountStylesheet, renderApp, scrollBy, scrollIntoView, scrollTo } from "@hewel/zgui";
import type { NativeNode, VirtualListController } from "@hewel/zgui";
export const hostApiVersion = 1;
const rows = Array.from({ length: 1000 }, (_, i) => ({ id: i, title: "Row " + i }));
const tiles = Array.from({ length: 800 }, (_, i) => ({ id: i, title: "Tile " + i }));
export function mount(root: NativeNode) {
  return renderApp(() => {
    mountStylesheet("reset", ":root { padding: 0; background: #10141c; color: #f8fafc; }");
    const [docScroll, setDocScroll] = createSignal<NativeNode | null>(null);
    const [targetHeading, setTargetHeading] = createSignal<NativeNode | null>(null);
    let vlistCtrl: VirtualListController | null = null;
    return (
      <column style={{ width: "640px", height: "540px", padding: "8px", gap: "8px" }}>
        <row style={{ gap: "6px", height: "32px", flexShrink: 0 }}>
          <Button testId="btn-scroll-to" onClick={() => scrollTo(docScroll, { top: 420, behavior: "instant" })}>To 420</Button>
          <Button testId="btn-scroll-by" onClick={() => scrollBy(docScroll, { top: 80, behavior: "instant" })}>By +80</Button>
          <Button testId="btn-into-view" onClick={() => scrollIntoView(targetHeading, { block: "start", behavior: "instant" })}>Heading</Button>
          <Button testId="btn-jump-list" onClick={() => vlistCtrl?.scrollToIndex(120, { align: "start", behavior: "instant" })}>Jump 120</Button>
        </row>
        <row style={{ width: "624px", height: "224px", gap: "12px", flexShrink: 0 }}>
          <VirtualList testId="vlist" each={rows} itemHeight={32} gap={4} overscan={2} initialHeight={224}
            controller={c => { vlistCtrl = c; }} style={{ width: "260px", height: "224px" }}>
            {(item, idx) => <box testId={"row-" + idx()} style={{ height: "32px", flexShrink: 0, backgroundColor: "#1e293b", padding: "4px" }}><text>{item.title}</text></box>}
          </VirtualList>
          <VirtualGrid testId="vgrid" each={tiles} itemHeight={48} columns={4} gap={6} overscan={1} initialWidth={340} initialHeight={224} style={{ width: "340px", height: "224px" }}>
            {(tile, idx) => <box testId={"tile-" + idx()} style={{ flex: 1, height: "48px", backgroundColor: "#0f766e", padding: "4px" }}><text>{tile.title}</text></box>}
          </VirtualGrid>
        </row>
        <scroll testId="doc-scroll" ref={setDocScroll} style={{ width: "600px", height: "240px", flexShrink: 0 }}>
          <column style={{ width: "100%", gap: "0px" }}>
            <box style={{ height: "900px", flexShrink: 0, backgroundColor: "#1e293b" }}><text>Top</text></box>
            <box testId="target-heading" ref={setTargetHeading} style={{ height: "40px", flexShrink: 0, backgroundColor: "#0f766e" }}><text>Target</text></box>
            <box style={{ height: "600px", flexShrink: 0, backgroundColor: "#1e293b" }}><text>Bottom</text></box>
          </column>
        </scroll>
      </column>
    );
  }, root);
}
`;

const VLIST_MEASURED_SOURCE = `
import { VirtualList, createSignal, renderApp, scrollBy } from "@hewel/zgui";
import type { NativeNode, VirtualListController } from "@hewel/zgui";
export const hostApiVersion = 1;
const rows = Array.from({ length: 2000 }, (_, i) => i);
export function mount(root: NativeNode) {
  let handle: VirtualListController, scroller: NativeNode;
  const [rowHeight, setRowHeight] = createSignal(60);
  return renderApp(() => (
    <column>
      <row>
        <control role="button" testId="jump" onClick={() => handle.scrollToIndex(1000, { align: "center" })}>Jump</control>
        <control role="button" testId="up" onClick={() => scrollBy(scroller, { top: -34 })}>Up</control>
        <control role="button" testId="smooth" onClick={() => handle.scrollToIndex(1500, { align: "center", behavior: "smooth" })}>Glide</control>
        <control role="button" testId="revisit" onClick={() => { setRowHeight(96); handle.scrollToIndex(1000, { align: "center" }); }}>Revisit</control>
      </row>
      <VirtualList ref={n => { scroller = n; }} testId="measured" each={rows} estimatedItemHeight={30} gap={4} overscan={1}
        initialHeight={160} style={{ height: "160px" }} controller={v => { handle = v; }}>
        {row => <box testId={"row-" + row} style={{ height: row === 1000 ? rowHeight() + "px" : row === 996 || (row > 1005 && row % 4 === 0) ? "60px" : row === 1001 ? "20px" : "30px" }}><text>Row {row}</text></box>}
      </VirtualList>
    </column>
  ), root);
}
`;

const VLIST_COMPRESSED_SOURCE = `
import { VirtualList, mountStylesheet, renderApp, scrollTo } from "@hewel/zgui";
import type { NativeNode, VirtualListController } from "@hewel/zgui";
export const hostApiVersion = 1;
const rows = Array.from({ length: 100_000 }, (_, i) => i);
export function mount(root: NativeNode) {
  let handle: VirtualListController, scroller: NativeNode;
  return renderApp(() => {
    mountStylesheet("reset", ":root { padding: 0; background: #10141c; color: #f8fafc; }");
    return (
      <column style={{ width: "420px", height: "260px", padding: "8px", gap: "8px" }}>
        <row style={{ height: "28px", gap: "8px", flexShrink: 0 }}>
          <control role="button" testId="btn-near-top" onClick={() => scrollTo(scroller, { top: 40, behavior: "instant" })}>NearTop</control>
          <control role="button" testId="btn-mid" onClick={() => handle.scrollToIndex(50_000, { align: "start", behavior: "instant" })}>Mid</control>
          <control role="button" testId="btn-end" onClick={() => handle.scrollToIndex(99_999, { align: "end", behavior: "instant" })}>End</control>
        </row>
        <VirtualList ref={n => { scroller = n; }} testId="compressed" each={rows} itemHeight={50} gap={2} overscan={2}
          initialHeight={200} style={{ width: "400px", height: "200px" }} controller={v => { handle = v; }}>
          {row => <box testId={"crow-" + row} style={{ height: "50px", flexShrink: 0, backgroundColor: "#1e293b" }}><text>Row {row}</text></box>}
        </VirtualList>
      </column>
    );
  }, root);
}
`;

const VSECTION_SHARED_SOURCE = `
import { VirtualSection, createSignal, mountStylesheet, renderApp } from "@hewel/zgui";
import type { NativeNode, VirtualListController } from "@hewel/zgui";
export const hostApiVersion = 1;
const rowsA = Array.from({ length: 200 }, (_, i) => i);
const rowsB = Array.from({ length: 200 }, (_, i) => i);
export function mount(root: NativeNode) {
  let ctrlA: VirtualListController, ctrlB: VirtualListController;
  return renderApp(() => {
    const [tallHeader, setTallHeader] = createSignal(false);
    mountStylesheet("reset", ":root { padding: 0; background: #10141c; color: #f8fafc; }");
    return (
      <column style={{ width: "420px", height: "260px", padding: "8px", gap: "8px" }}>
        <row style={{ height: "28px", gap: "8px", flexShrink: 0 }}>
          <control role="button" testId="btn-expand-header" onClick={() => setTallHeader(true)}>Expand</control>
          <control role="button" testId="btn-jump-b" onClick={() => ctrlB.scrollToIndex(50, { align: "start", behavior: "instant" })}>JumpB</control>
          <control role="button" testId="btn-jump-a" onClick={() => ctrlA.scrollToIndex(0, { align: "start", behavior: "instant" })}>JumpA</control>
        </row>
        <scroll testId="shared-scroll" style={{ width: "400px", height: "200px" }}>
          <column style={{ width: "100%" }}>
            <box testId="hero-header" style={{ width: "100%", height: tallHeader() ? "360px" : "80px", flexShrink: 0, backgroundColor: "#334155" }}><text>Header</text></box>
            <VirtualSection testId="sec-a" each={rowsA} itemHeight={32} overscan={2} initialHeight={200} controller={c => { ctrlA = c; }}>
              {row => <box testId={"sa-" + row} style={{ height: "32px", flexShrink: 0 }}><text>A{row}</text></box>}
            </VirtualSection>
            <VirtualSection testId="sec-b" each={rowsB} estimatedItemHeight={40} overscan={2} initialHeight={200} controller={c => { ctrlB = c; }}>
              {row => <box testId={"sb-" + row} style={{ height: row === 49 ? "64px" : "40px", flexShrink: 0 }}><text>B{row}</text></box>}
            </VirtualSection>
            <box style={{ display: "none" }}>
              <VirtualSection testId="sec-hidden" each={rowsA} itemHeight={32} overscan={2} initialHeight={200}>
                {row => <box testId={"sh-" + row} style={{ height: "32px", flexShrink: 0 }}><text>H{row}</text></box>}
              </VirtualSection>
            </box>
          </column>
        </scroll>
      </column>
    );
  }, root);
}
`;

const BREADCRUMB_MARQUEE_SOURCE = `
import { VirtualGrid, createSignal, focus, renderApp, scrollTo } from "@hewel/zgui";
import type { NativeNode } from "@hewel/zgui";
import { Breadcrumb, BreadcrumbEllipsis, BreadcrumbItem, BreadcrumbLink, BreadcrumbList, BreadcrumbPage, BreadcrumbSeparator, ThemeProvider } from "@hewel/zgui/components";
import { createMarqueeSelection, createSelectionModel } from "@hewel/zgui/primitives";
export const hostApiVersion = 1;
const items = Array.from({ length: 36 }, (_, i) => i);
export function mount(root: NativeNode) {
  return renderApp(() => {
    const [grid, setGrid] = createSignal<NativeNode | null>(null), [page, setPage] = createSignal("Photos");
    const selection = createSelectionModel({ items: () => items });
    const marquee = createMarqueeSelection({
      container: grid, selection,
      resolveIntersectingKeys: ({ x, y, width, height }) => {
        const keys = [];
        for (let r = Math.floor(y / 30); r < Math.min(12, Math.ceil((y + height) / 30)); r++)
          for (let c = Math.floor(x / 80); c < Math.min(3, Math.ceil((x + width) / 80)); c++) keys.push(r * 3 + c);
        return keys;
      },
    });
    return (
      <ThemeProvider>
        <column>
          <Breadcrumb testId="crumbs"><BreadcrumbList testId="crumb-list">
            <BreadcrumbItem><BreadcrumbLink testId="home" onClick={() => setPage("Home")}>Home</BreadcrumbLink></BreadcrumbItem>
            <BreadcrumbSeparator /><BreadcrumbItem><BreadcrumbEllipsis /></BreadcrumbItem><BreadcrumbSeparator />
            <BreadcrumbItem><BreadcrumbPage testId="page">{page()}</BreadcrumbPage></BreadcrumbItem>
          </BreadcrumbList></Breadcrumb>
          <control tabIndex={0} testId="prepare" onClick={() => { const n = grid(); if (!n) return; scrollTo(n, { top: 90, behavior: "instant" }); focus(n); selection.selectSingle(0); }}>Prepare</control>
          <VirtualGrid ref={setGrid} testId="grid" each={items} columns={3} itemHeight={30} keyed={i => i}
            initialWidth={252} initialHeight={100} overscan={0} tabIndex={0} style={{ width: "252px", height: "100px" }}
            onKeyDown={selection.handleKeyDown} onPointerDown={marquee.onPointerDown} onPointerMove={marquee.onPointerMove}
            onPointerUp={marquee.onPointerUp} onPointerCancel={marquee.onPointerCancel}>
            {item => <box testId={"tile-" + item()} selected={selection.isSelected(item())} style={{ width: "80px", height: "30px" }}><text>{"Tile " + item()}</text></box>}
          </VirtualGrid>
          <text testId="keys">{[...selection.selectedKeys()].sort((a, b) => a - b).join(",") || "none"}</text>
          <text testId="drag">{marquee.active() ? "dragging" : "idle"}</text>
        </column>
      </ThemeProvider>
    );
  }, root);
}
`;

const ROUTER_SOURCE = `
import { Button, createSignal, renderApp } from "@hewel/zgui";
import type { NativeNode } from "@hewel/zgui";
import { Link, Outlet, RouterProvider, createRouter, useBeforeLeave, useLocation, useParams, useRouter } from "@hewel/zgui/router";
export const hostApiVersion = 1;
export function mount(root: NativeNode) {
  return renderApp(() => {
    const [dirty, setDirty] = createSignal(false), [vetoCount, setVetoCount] = createSignal(0);
    let layoutMounts = 0;
    function MainLayout() {
      layoutMounts += 1;
      const router = useRouter(), loc = useLocation();
      return (
        <column style="gap: 6px; padding: 8px; border: 1px solid #555; flex: 1">
          <text testId="main-layout-mounts">{String(layoutMounts)}</text>
          <text testId="main-path">{loc().pathname + loc().search}</text>
          <row style="gap: 6px">
            <Link testId="nav-home" to="/">Home</Link>
            <Link testId="nav-doc-1" to="/docs/:id" params={{ id: "readme" }}>Readme</Link>
            <Link testId="nav-doc-2" to="/docs/:id" params={{ id: "guide" }} search={{ tab: "api" }}>Guide</Link>
            <Button testId="btn-back" onClick={() => { void router.back(); }}>Back</Button>
            <Button testId="btn-forward" onClick={() => { void router.forward(); }}>Forward</Button>
          </row>
          <Outlet />
        </column>
      );
    }
    function DocView() {
      const params = useParams<"/docs/:id">();
      useBeforeLeave(e => { if (dirty()) { setVetoCount(n => n + 1); e.preventDefault(); } });
      return (
        <column style="gap: 4px">
          <text testId="main-view">{"DOC:" + params().id}</text>
          <Button testId="btn-toggle-dirty" onClick={() => setDirty(v => !v)}>{dirty() ? "Dirty:ON" : "Dirty:OFF"}</Button>
        </column>
      );
    }
    function SideView() {
      const router = useRouter(), loc = useLocation();
      return (
        <column style="gap: 6px; padding: 8px; border: 1px solid #555; width: 220px">
          <text testId="side-path">{loc().pathname}</text>
          <Button testId="btn-side-next" onClick={() => { void router.navigate("/inspect/42"); }}>Inspect</Button>
          <Outlet />
        </column>
      );
    }
    const mainRouter = createRouter([{ path: "/", component: MainLayout, children: [{ path: "", component: () => <text testId="main-view">HOME</text> }, { path: "docs/:id", component: DocView }] }] as const, { initialPath: "/" });
    const sideRouter = createRouter([{ path: "/", component: SideView, children: [{ path: "", component: () => <text testId="side-view">SIDE:ROOT</text> }, { path: "inspect/:item", component: () => { const p = useParams<"/inspect/:item">(); return <text testId="side-view">{"SIDE:" + p().item}</text>; } }] }] as const, { initialPath: "/" });
    return (
      <column style="width: 100%; height: 100%; padding: 8px; gap: 8px">
        <text testId="veto-count">{String(vetoCount())}</text>
        <row style="gap: 8px; flex: 1"><RouterProvider router={mainRouter} /><RouterProvider router={sideRouter} /></row>
      </column>
    );
  }, root);
}
`;

let temp;
const bundles = {};
let clipFixturePath;
let dndFixturePath;

before(async () => {
  temp = await createTempWorkspace("preview-editing-selection-");
  const specs = [
    ["keyChar", KEYBOARD_CHAR_SOURCE],
    ["ptrBounds", POINTER_BOUNDARIES_SOURCE],
    ["editSel", EDITING_SELECTION_SOURCE],
    ["docSel", DOC_SELECTION_SOURCE, { capabilities: { clipboard: { read: true } } }],
    ["dnd", DND_SOURCE],
    ["vlistMain", VLIST_GRID_IMPERATIVE_SOURCE],
    ["vlistMeasured", VLIST_MEASURED_SOURCE],
    ["vlistCompressed", VLIST_COMPRESSED_SOURCE],
    ["vsectionShared", VSECTION_SHARED_SOURCE],
    ["marquee", BREADCRUMB_MARQUEE_SOURCE],
    ["router", ROUTER_SOURCE],
  ];
  for (const [k, src, extra = {}] of specs) {
    const slug = k.replace(/[A-Z]/g, c => `-${c.toLowerCase()}`);
    bundles[k] = await buildFixtureApp(path.join(temp.dir, `app-${slug}`), `esv-${slug}`, src, {
      rawSource: true,
      ...extra,
    });
  }
  clipFixturePath = path.join(temp.dir, "clip-fixture.json");
  await writeJson(clipFixturePath, {
    schemaVersion: 1,
    id: "doc-select-fixture",
    services: { clipboard: {} },
    events: [],
  });
  dndFixturePath = path.join(temp.dir, "dnd-fixture.json");
  await writeJson(dndFixturePath, {
    schemaVersion: 1,
    id: "dnd-fixture",
    services: {
      files: {
        dirs: ["/home/preview/Incoming", "/home/preview/Incoming/Album"],
        files: {
          "/home/preview/Incoming/dropped.md": "hello from external drop",
          "/home/preview/Incoming/Album/photo.txt": "inside album",
        },
        symlinks: { "/home/preview/Incoming/Album/outside": "/home/preview/Incoming/dropped.md" },
      },
    },
    events: [],
  });
});

after(async () => {
  await temp?.cleanup();
});

let serial = 0;
const id = () => `step-${++serial}`;
const click = testId => ({
  id: id(),
  op: "pointer.click",
  target: { surface: "main", testId },
  button: "primary",
});
const ptrTarget = (op, testId) => ({
  id: id(),
  op,
  target: { surface: "main", testId },
  ...(op === "pointer.move" ? {} : { button: "primary" }),
});
const move = (x, y) => ({ id: id(), op: "pointer.move", surface: "main", position: { x, y } });
const key = (name, modifiers) => ({
  id: id(),
  op: "key.press",
  surface: "main",
  key: name,
  ...(modifiers ? { modifiers } : {}),
});
const char = (text, modifiers) => key({ character: text }, modifiers);
const commit = text => ({ id: id(), op: "text.commit", surface: "main", text });
const check = (testId, property, equals) => ({
  id: id(),
  op: "assert",
  target: { surface: "main", testId },
  check: { property, equals },
});
const cap = (captureId, extra = {}) => ({ id: id(), op: "capture", captureId, ...extra });
const adv = byMs => ({ id: id(), op: "clock.advance", byMs });
const run = (variant, name, steps, opts = {}) =>
  runScenario({
    projectDir: temp.dir,
    bundle: bundles[variant],
    name,
    id: `esv-${name}`,
    requiredCapabilities: [],
    steps,
    ...opts,
  });

test("native Key::Character payloads, pointerenter/leave subtree boundaries, capture phase, and expired event snapshot authority", async () => {
  // 1. Key::Character unicode, named vs char keys, modifiers, preventDefault, IME commit & steps.jsonl bursts
  const keySteps = [
    click("target"),
    check("target", "focused", true),
    check("clicks", "text", "1"),
    char("\u00e9"),
    check("down", "text", "e9|e9|e9|0000"),
    check("up", "text", "e9|e9|e9|0000"),
    check("clicks", "text", "1"),
    char("e\u0301"),
    check("down", "text", "65.301|65.301|65.301|0000"),
    check("up", "text", "65.301|65.301|65.301|0000"),
    char("\u{10437}"),
    check("down", "text", "10437|10437|10437|0000"),
    check("up", "text", "10437|10437|10437|0000"),
    click("inspect"),
    check("retained", "text", "10437|10437|10437|0000"),
    check("authority", "text", "expired"),
    click("target"),
    check("clicks", "text", "2"),
    char("Enter"),
    check("down", "text", "45.6e.74.65.72|45.6e.74.65.72|45.6e.74.65.72|0000"),
    check("clicks", "text", "2"),
    key("Enter"),
    check("down", "text", "45.6e.74.65.72|none|45.6e.74.65.72|0000"),
    check("clicks", "text", "3"),
    char(" "),
    check("down", "text", "20|20|20|0000"),
    check("clicks", "text", "3"),
    key("Space"),
    check("down", "text", "20|none|20|0000"),
    check("clicks", "text", "4"),
    char("a", ["Shift", "Control"]),
    check("down", "text", "61|61|61|1100"),
    check("up", "text", "61|61|61|1100"),
    char("b"),
    check("down", "text", "62|62|62|0000"),
    check("events", "text", "9"),
    click("editor"),
    check("editor", "focused", true),
    char("\u00e9"),
    check("editor", "value", "\u00e9"),
    char("x"),
    check("editor", "value", "\u00e9"),
    key("Space"),
    check("editor", "value", "\u00e9 "),
    check("events", "text", "12"),
    commit("Q"),
    check("editor", "value", "\u00e9 Q"),
    check("events", "text", "12"),
  ];
  const kc = await run("keyChar", "keyboard-character", keySteps, {
    requiredCapabilities: [
      "pixels",
      "virtual-time",
      "selectors.test-id",
      "input.pointer",
      "input.keyboard",
      "input.text",
      "tree.inspect",
    ],
  });
  const trace = (await readFile(path.join(kc.out, "steps.jsonl"), "utf8"))
    .trim()
    .split("\n")
    .map(JSON.parse);
  const presses = keySteps.filter(s => s.op === "key.press"),
    pressRows = trace.filter(r => r.op === "key.press");
  assert.equal(pressRows.length, presses.length);
  for (const [i, row] of pressRows.entries()) {
    assert.deepEqual(row.result.key, presses[i].key);
    assert.deepEqual(row.result.modifiers, presses[i].modifiers ?? []);
    assert.deepEqual(row.result.burst, ["modifiers", "key.down", "key.up", "modifiers.clear"]);
    assert.equal(row.result.surface, "main");
  }
  assert.deepEqual(
    trace.filter(r => r.op === "text.commit").map(r => r.result.burst),
    [["native.ime.commit"]],
  );

  // 2. Pointer boundary enter/leave subtree semantics, capture phase, snapshot expiry & remount
  const pb = await run(
    "ptrBounds",
    "pointer-boundaries",
    [
      key("Tab"),
      check("toggle", "focused", true),
      move(105, 105),
      check("region-count", "text", "1/0"),
      check("a-count", "text", "0/0"),
      check("b-count", "text", "0/0"),
      check("last", "text", "pointerenter|105,105|mouse"),
      move(150, 140),
      check("region-count", "text", "1/0"),
      check("a-count", "text", "1/0"),
      check("capture", "text", "capture|true"),
      move(250, 140),
      check("region-count", "text", "1/0"),
      check("a-count", "text", "1/1"),
      check("b-count", "text", "1/0"),
      cap("inside"),
      move(380, 280),
      check("region-count", "text", "1/1"),
      check("b-count", "text", "1/1"),
      move(150, 140),
      check("region-count", "text", "2/1"),
      check("a-count", "text", "2/1"),
      key("Space"),
      check("region", "exists", false),
      check("retained", "text", "pointerenter|150,140"),
      check("authority", "text", "expired"),
      move(20, 200),
      check("region-count", "text", "2/1"),
      key("Space"),
      check("region", "exists", true),
      move(250, 140),
      check("region-count", "text", "3/1"),
      check("b-count", "text", "2/1"),
      cap("remounted"),
    ],
    {
      requiredCapabilities: [
        "pixels",
        "virtual-time",
        "selectors.test-id",
        "input.pointer",
        "input.keyboard",
        "tree.inspect",
      ],
    },
  );
  const [inside, remounted] = await Promise.all(
    ["inside", "remounted"].map(n => readTree(pb.out, n)),
  );
  for (const tid of ["region", "a", "b"])
    assert.notEqual(getNode(inside, tid).token, getNode(remounted, tid).token);
  const hasPt = (r, x, y) => x >= r.x && x < r.x + r.width && y >= r.y && y < r.y + r.height;
  assert.ok(
    hasPt(getNode(inside, "region").boundsLogical, 105, 105) &&
      !hasPt(getNode(inside, "a").boundsLogical, 105, 105),
  );
  assert.ok(
    hasPt(getNode(inside, "a").boundsLogical, 150, 140) &&
      hasPt(getNode(inside, "b").boundsLogical, 250, 140) &&
      !hasPt(getNode(inside, "region").boundsLogical, 380, 280),
  );
});

test(
  "TextArea UTF-16 editing selection (CJK/emoji/surrogate clamp) and reverse cross-block document selection with clipboard copy, rewrap pixels, and detach cleanup",
  { timeout: 60000 },
  async () => {
    // 1. TextArea UTF-16 editing selection
    await run(
      "editSel",
      "editing-selection",
      [
        adv(32),
        click("btn-select-cjk-emoji"),
        check("polled-sel", "text", "1:4:中🙂"),
        click("btn-wrap-bold"),
        check("value-out", "text", "A**中🙂**B"),
        check("polled-sel", "text", "3:6:中🙂"),
        adv(32),
        click("btn-read"),
        check("polled-sel", "text", "3:6:中🙂"),
        click("btn-select-all"),
        check("polled-sel", "text", "0:9:A**中🙂**B"),
        adv(32),
        commit("你好🎉"),
        check("value-out", "text", "你好🎉"),
        check("event-sel", "text", "4:4"),
        click("btn-clamp-surrogate"),
        check("polled-sel", "text", "2:2:"),
      ],
      {
        width: 640,
        height: 300,
        scale: 1,
        requiredCapabilities: [
          "pixels",
          "virtual-time",
          "selectors.test-id",
          "input.pointer",
          "input.text",
          "tree.inspect",
        ],
      },
    );

    // 2. Document selection: probe bounds -> reverse cross-block drag -> Ctrl+C -> resize rewrap pixels -> detach cleanup
    const docCaps = [
      "pixels",
      "virtual-time",
      "selectors.test-id",
      "input.pointer",
      "input.keyboard",
      "tree.inspect",
      "surface.resize",
    ];
    const probe = await run("docSel", "doc-sel-probe", [adv(32), cap("initial")], {
      fixture: clipFixturePath,
      width: 520,
      height: 360,
      scale: 1,
      requiredCapabilities: docCaps,
    });
    const tInit = await readTree(probe.out, "initial");
    const hBox = getNode(tInit, "blk-heading").boundsLogical,
      cBox = getNode(tInit, "blk-cell-b").boundsLogical;
    const startX = cBox.x + cBox.width + 6,
      startY = cBox.y + cBox.height * 0.5;
    const endX = Math.max(1, hBox.x - 4),
      endY = hBox.y + hBox.height * 0.5;

    const { out } = await run(
      "docSel",
      "doc-sel-full",
      [
        adv(32),
        cap("before-select"),
        {
          id: id(),
          op: "pointer.down",
          surface: "main",
          position: { x: startX, y: startY },
          button: "primary",
        },
        move(startX, (startY + endY) * 0.5),
        move(endX, endY),
        {
          id: id(),
          op: "pointer.up",
          surface: "main",
          position: { x: endX, y: endY },
          button: "primary",
        },
        adv(32),
        cap("selected-wide"),
        char("c", ["Control"]),
        adv(32),
        click("btn-inspect"),
        click("btn-read-clip"),
        adv(32),
        cap("after-copy"),
        { id: id(), op: "surface.resize", surface: "main", width: 220, height: 420 },
        adv(64),
        click("btn-inspect"),
        adv(32),
        cap("selected-narrow"),
        click("btn-detach"),
        adv(32),
        click("btn-inspect"),
        adv(32),
        cap("after-detach"),
      ],
      {
        fixture: clipFixturePath,
        width: 520,
        height: 360,
        scale: 1,
        requiredCapabilities: docCaps,
      },
    );

    const countBand = (img, rect) => {
      let n = 0;
      for (
        let y = Math.max(0, Math.floor(rect.y));
        y < Math.min(img.height, Math.ceil(rect.y + rect.height));
        y++
      ) {
        for (
          let x = Math.max(0, Math.floor(rect.x));
          x < Math.min(img.width, Math.ceil(rect.x + rect.width));
          x++
        ) {
          const [r, g, b] = pixelAt(img, x, y);
          // rgb(0, 102, 204) @ 0.30 over #ffffff blends to ~(179, 209, 240).
          if (Math.abs(r - 179) <= 8 && Math.abs(g - 209) <= 8 && Math.abs(b - 240) <= 8) n += 1;
        }
      }
      return n;
    };
    const expectedText = "标题🚀Title\n你好世界 alpha beta gamma delta مرحبا end\nCellA\tCellB🚀";
    const [tWide, tCopy, tNarrow, tDetach] = await Promise.all(
      ["selected-wide", "after-copy", "selected-narrow", "after-detach"].map(n => readTree(out, n)),
    );
    const selJson = JSON.parse(getNode(tCopy, "sel-readout").text);
    assert.equal(selJson.anchorOffset, "CellB🚀".length);
    assert.equal(selJson.focusOffset, 0);
    assert.equal(selJson.isCollapsed, false);
    assert.equal(selJson.text, expectedText);
    assert.equal(getNode(tCopy, "clip-readout").text, expectedText);
    assert.equal(JSON.parse(getNode(tNarrow, "sel-readout").text).text, expectedText);
    assert.equal(getNode(tDetach, "sel-readout").text, "none");

    const [pngBefore, pngWide, pngNarrow, pngDetach] = await Promise.all(
      ["before-select", "selected-wide", "selected-narrow", "after-detach"].map(n =>
        readPng(path.join(out, `captures/${n}.png`)),
      ),
    );
    const widePara = getNode(tWide, "blk-para").boundsLogical,
      narrowPara = getNode(tNarrow, "blk-para").boundsLogical,
      detachPara = getNode(tDetach, "blk-para").boundsLogical;
    assert.ok(countBand(pngWide, widePara) > countBand(pngBefore, widePara) + 800);
    assert.ok(narrowPara.height > widePara.height + 10);
    const lowerOf = rect => ({
      x: rect.x,
      y: rect.y + rect.height * 0.5,
      width: rect.width,
      height: rect.height * 0.5,
    });
    assert.ok(
      countBand(pngNarrow, lowerOf(narrowPara)) > countBand(pngDetach, lowerOf(detachPara)) + 400,
    );
  },
);

test("DnD internal capture reorder, Escape cancel, external file+dir drop with symlink escape, and outbound live-press check", async () => {
  const { out } = await run(
    "dnd",
    "dnd-all",
    [
      // Internal reorder with pointer capture + Escape cancel
      ptrTarget("pointer.down", "row-Alpha"),
      ptrTarget("pointer.move", "row-Gamma"),
      ptrTarget("pointer.up", "row-Gamma"),
      adv(16),
      cap("reorder"),
      ptrTarget("pointer.down", "row-Beta"),
      key("Escape"),
      ptrTarget("pointer.up", "row-Beta"),
      adv(16),
      cap("esc"),
      // Scroll unfocused drop zone into view while keeping TextField focused; reject non-accepting target; drop file & folder+symlink
      click("btn-prep"),
      adv(16),
      {
        id: id(),
        op: "drag.drop",
        target: { surface: "main", testId: "reject-drop-zone" },
        paths: ["/home/preview/Incoming/dropped.md"],
      },
      {
        id: id(),
        op: "drag.enter",
        target: { surface: "main", testId: "scrolled-drop-zone" },
        paths: ["/home/preview/Incoming/dropped.md"],
      },
      { id: id(), op: "drag.move", target: { surface: "main", testId: "scrolled-drop-zone" } },
      {
        id: id(),
        op: "drag.drop",
        target: { surface: "main", testId: "scrolled-drop-zone" },
        paths: ["/home/preview/Incoming/dropped.md"],
      },
      adv(32),
      cap("done"),
      {
        id: id(),
        op: "drag.enter",
        target: { surface: "main", testId: "scrolled-drop-zone" },
        paths: ["/home/preview/Incoming/Album", "/home/preview/Incoming/dropped.md"],
      },
      {
        id: id(),
        op: "drag.drop",
        action: "copy",
        target: { surface: "main", testId: "scrolled-drop-zone" },
        paths: ["/home/preview/Incoming/Album", "/home/preview/Incoming/dropped.md"],
      },
      cap("mismatch"),
      {
        id: id(),
        op: "drag.enter",
        target: { surface: "main", testId: "scrolled-drop-zone" },
        paths: ["/home/preview/Incoming/Album", "/home/preview/Incoming/dropped.md"],
      },
      { id: id(), op: "drag.move", target: { surface: "main", testId: "scrolled-drop-zone" } },
      {
        id: id(),
        op: "drag.drop",
        action: "move",
        target: { surface: "main", testId: "scrolled-drop-zone" },
        paths: ["/home/preview/Incoming/Album", "/home/preview/Incoming/dropped.md"],
      },
      adv(32),
      cap("folder"),
      // Outbound Copy/Move drag enforces live pointer press serial
      click("btn-before"),
      ptrTarget("pointer.down", "outbound-source"),
      ptrTarget("pointer.up", "outbound-source"),
      adv(16),
      cap("outbound"),
    ],
    { fixture: dndFixturePath },
  );
  const [tReorder, tEsc, tDone, tMismatch, tFolder, tOut] = await Promise.all(
    ["reorder", "esc", "done", "mismatch", "folder", "outbound"].map(n => readTree(out, n)),
  );
  assert.equal(getNode(tReorder, "order-log").text, "Beta,Gamma,Alpha");
  assert.equal(getNode(tReorder, "end-log").text, "dropped=true,effect=move,reason=drop");
  assert.equal(getNode(tEsc, "end-log").text, "dropped=false,effect=none,reason=escape");
  assert.equal(
    getNode(tDone, "hover-log").text,
    "enter:external:text/uri-list,text/markdown:n=1:leak=false",
  );
  assert.equal(
    getNode(tDone, "drop-log").text,
    "name=dropped.md,mode=read,text=hello from external drop",
  );
  assert.equal(getNode(tDone, "focused-drop-log").text, "CLEAN");
  assert.equal(getNode(tDone, "rejected-drop-log").text, "CLEAN");
  assert.equal(getNode(tMismatch, "drop-log").text, getNode(tDone, "drop-log").text);
  assert.equal(
    getNode(tFolder, "hover-log").text,
    "enter:external:text/uri-list,inode/directory,text/markdown:n=2:leak=false",
  );
  assert.equal(
    getNode(tFolder, "drop-log").text,
    "effect=move,files=1,name=Album,mode=read,dir=true,entries=photo.txt,escape=E_PATH_ESCAPE",
  );
  assert.equal(getNode(tOut, "before-press").text, "DENIED:E_DRAG_NO_LIVE_PRESS");
  assert.match(getNode(tOut, "during-press").text, /^STARTED:\d+$/);
  assert.equal(getNode(tOut, "outbound-end").text, "accepted=false,effect=none,reason=cancel");
  assert.equal(getNode(tOut, "after-release").text, "DENIED:E_DRAG_NO_LIVE_PRESS");
});

test(
  "VirtualList/VirtualGrid (1k+800 default budget, imperative scroll, measured variable rows, 100k 4M px compressed extent)",
  { timeout: 60000 },
  async () => {
    // 1. 1k VirtualList + 800 VirtualGrid within default QuickJS budget + imperative scrollTo/scrollBy/scrollIntoView/scrollToIndex
    const main = await run(
      "vlistMain",
      "vlist-main",
      [
        adv(32),
        cap("initial"),
        {
          id: id(),
          op: "wheel",
          target: { surface: "main", testId: "vlist" },
          delta: { x: 0, y: 1800, unit: "pixels" },
        },
        adv(500),
        cap("scrolled"),
        click("btn-scroll-to"),
        adv(32),
        cap("after-to"),
        click("btn-scroll-by"),
        adv(32),
        cap("after-by"),
        click("btn-into-view"),
        click("btn-jump-list"),
        adv(32),
        cap("final"),
      ],
      { width: 640, height: 540, scale: 1 },
    );
    const has = (t, tid) => t.nodes.some(n => n.testId === tid);
    const [t0, tScr, tTo, tBy, tFin] = await Promise.all(
      ["initial", "scrolled", "after-to", "after-by", "final"].map(n => readTree(main.out, n)),
    );
    assert.ok(has(t0, "row-0") && !has(t0, "row-500") && has(t0, "tile-0") && !has(t0, "tile-799"));
    assert.ok(Math.abs(getNode(t0, "vlist").scrollMetrics.contentHeight - 35996) <= 4);
    assert.ok(Math.abs(getNode(t0, "vgrid").scrollMetrics.contentHeight - 10794) <= 4);
    assert.ok(
      getNode(tScr, "vlist").scrollMetrics.offsetY > 1000 &&
        !has(tScr, "row-0") &&
        has(tScr, "row-50"),
    );
    assert.ok(Math.abs(getNode(tTo, "doc-scroll").scrollMetrics.offsetY - 420) <= 2);
    assert.ok(Math.abs(getNode(tBy, "doc-scroll").scrollMetrics.offsetY - 500) <= 2);
    assert.ok(Math.abs(getNode(tFin, "doc-scroll").scrollMetrics.offsetY - 900) <= 4);
    assert.ok(
      Math.abs(getNode(tFin, "vlist").scrollMetrics.offsetY - 4320) <= 4 &&
        has(tFin, "row-120") &&
        !has(tFin, "row-0"),
    );

    // 2. Measured variable rows, upward overscan anchor stability, smooth glide & offscreen height resize
    const meas = await run(
      "vlistMeasured",
      "vlist-measured",
      [
        click("jump"),
        adv(200),
        cap("jump"),
        click("up"),
        adv(200),
        cap("up"),
        click("smooth"),
        adv(1500),
        cap("smooth"),
        click("revisit"),
        adv(200),
        cap("revisit"),
      ],
      { width: 480, height: 260, scale: 1 },
    );
    const [mJump, mUp, mSmooth, mRevisit] = await Promise.all(
      ["jump", "up", "smooth", "revisit"].map(n => readTree(meas.out, n)),
    );
    const vp = getNode(mJump, "measured").boundsLogical,
      b1000 = getNode(mJump, "row-1000").boundsLogical,
      b1001 = getNode(mJump, "row-1001").boundsLogical;
    assert.equal(b1000.height, 60);
    assert.equal(b1001.height, 20);
    assert.ok(Math.abs(b1001.y - b1000.y - 64) <= 1 && Math.abs(b1000.y + 30 - (vp.y + 80)) <= 1);
    assert.ok(!has(mJump, "row-996") && has(mUp, "row-996") && !has(mUp, "row-0"));
    assert.ok(Math.abs(getNode(mUp, "row-1000").boundsLogical.y - b1000.y - 34) <= 2);
    const sm = getNode(mSmooth, "row-1500").boundsLogical,
      rv = getNode(mRevisit, "row-1000").boundsLogical;
    assert.ok(Math.abs(sm.y + sm.height / 2 - (vp.y + 80)) <= 1);
    assert.ok(rv.height === 96 && Math.abs(rv.y + 48 - (vp.y + 80)) <= 1);

    // 3. 100k compressed VirtualList capped at 4,000,000px extent reaching exact last row
    const comp = await run(
      "vlistCompressed",
      "vlist-compressed",
      [
        adv(32),
        cap("initial"),
        click("btn-near-top"),
        adv(64),
        cap("near-top"),
        click("btn-mid"),
        adv(64),
        cap("mid"),
        click("btn-end"),
        adv(64),
        cap("end"),
      ],
      { width: 420, height: 260, scale: 1 },
    );
    const [cInit, cNear, cMid, cEnd] = await Promise.all(
      ["initial", "near-top", "mid", "end"].map(n => readTree(comp.out, n)),
    );
    assert.ok(
      Math.abs(getNode(cInit, "compressed").scrollMetrics.contentHeight - 4_000_000) <= 4 &&
        has(cInit, "crow-0") &&
        !has(cInit, "crow-99999"),
    );
    assert.ok(
      Math.abs(getNode(cNear, "compressed").scrollMetrics.contentHeight - 4_000_000) <= 4 &&
        has(cNear, "crow-1"),
    );
    assert.ok(
      Math.abs(
        getNode(cMid, "crow-50000").boundsLogical.y - getNode(cMid, "compressed").boundsLogical.y,
      ) <= 2,
    );
    const endPort = getNode(cEnd, "compressed").boundsLogical,
      lastRow = getNode(cEnd, "crow-99999").boundsLogical;
    assert.ok(Math.abs(lastRow.y + lastRow.height - (endPort.y + endPort.height)) <= 2);

    // 4. Shared <scroll> with dynamic header + two <VirtualSection> instances (offscreen 0-row unmounting & cross-section scrollToIndex)
    const sec = await run(
      "vsectionShared",
      "vsection-shared",
      [
        adv(32),
        cap("initial"),
        click("btn-expand-header"),
        adv(64),
        cap("expanded"),
        click("btn-jump-b"),
        adv(96),
        cap("jumped-b"),
      ],
      { width: 420, height: 260, scale: 1 },
    );
    const [sInit, sExp, sJumpB] = await Promise.all(
      ["initial", "expanded", "jumped-b"].map(n => readTree(sec.out, n)),
    );
    // Initial: header=80 + secA=6400 + secB=8000 => contentHeight=14480; secA visible, secB completely offscreen (0 sb-* rows).
    assert.ok(
      Math.abs(getNode(sInit, "shared-scroll").scrollMetrics.contentHeight - 14_480) <= 4 &&
        has(sInit, "sa-0") &&
        !sInit.nodes.some(
          n =>
            typeof n.testId === "string" &&
            (n.testId.startsWith("sb-") || n.testId.startsWith("sh-")),
        ),
    );
    // Expanded header (360px > 200px viewport + 64px overscan): both secA and secB are completely below viewport + overscan -> 0 rows mounted!
    assert.ok(
      !sExp.nodes.some(
        n =>
          typeof n.testId === "string" &&
          (n.testId.startsWith("sa-") || n.testId.startsWith("sb-") || n.testId.startsWith("sh-")),
      ),
    );
    // Jumped to secB row 50 (row 49 measured 64px instead of 40px -> realigns so sb-50 sits at top of shared-scroll, while secA and hidden sec have 0 rows mounted).
    const sharedPort = getNode(sJumpB, "shared-scroll").boundsLogical;
    const sb50 = getNode(sJumpB, "sb-50").boundsLogical;
    assert.ok(
      !sJumpB.nodes.some(
        n =>
          typeof n.testId === "string" &&
          (n.testId.startsWith("sa-") || n.testId.startsWith("sh-")),
      ) && Math.abs(sb50.y - sharedPort.y) <= 2,
    );
  },
);

test("Breadcrumb keyboard/ariaCurrent, createSelectionModel + createMarqueeSelection in scrolled VirtualGrid, and multi-instance Router", async () => {
  // 1. Breadcrumb + selection model + marquee autoscroll in scrolled VirtualGrid
  const allItems = Array.from({ length: 36 }, (_, i) => i).join(",");
  const mq = await run(
    "marquee",
    "breadcrumb-marquee",
    [
      key("Tab"),
      key("Space"),
      check("page", "text", "Home"),
      click("prepare"),
      key("ArrowRight", ["Shift"]),
      check("keys", "text", "0,1"),
      char("a", ["Control"]),
      check("keys", "text", allItems),
      key("Escape"),
      check("keys", "text", "none"),
      ptrTarget("pointer.down", "tile-9"),
      ptrTarget("pointer.move", "tile-16"),
      check("drag", "text", "dragging"),
      check("keys", "text", "9,10,12,13,15,16"),
      ptrTarget("pointer.move", "tile-19"),
      adv(80),
      check("tile-22", "exists", true),
      ptrTarget("pointer.up", "tile-22"),
      check("drag", "text", "idle"),
      cap("final"),
    ],
    { requiredCapabilities: ["pixels", "virtual-time", "selectors.test-id", "tree.inspect"] },
  );
  const mqTree = await readTree(mq.out, "final");
  assert.equal(getNode(mqTree, "crumbs").role, "navigation");
  assert.equal(getNode(mqTree, "crumbs").name, "Breadcrumb");
  assert.equal(getNode(mqTree, "crumb-list").role, "list");
  assert.equal(getNode(mqTree, "page").role, "label");
  assert.deepEqual(
    mqTree.semanticProjection.nodes.filter(n => n.ariaCurrent === "page").map(n => n.role),
    ["label"],
  );

  // 2. Multi-instance RouterProvider, nested Outlet, Link params/search, back/forward, and useBeforeLeave veto
  await run(
    "router",
    "router-multi-instance",
    [
      adv(32),
      check("main-view", "text", "HOME"),
      check("side-view", "text", "SIDE:ROOT"),
      check("main-layout-mounts", "text", "1"),
      click("nav-doc-1"),
      check("main-view", "text", "DOC:readme"),
      check("main-path", "text", "/docs/readme"),
      check("main-layout-mounts", "text", "1"),
      click("btn-toggle-dirty"),
      click("nav-doc-2"),
      check("main-view", "text", "DOC:readme"),
      check("veto-count", "text", "1"),
      click("btn-side-next"),
      check("side-view", "text", "SIDE:42"),
      check("main-view", "text", "DOC:readme"),
      click("btn-toggle-dirty"),
      click("nav-doc-2"),
      check("main-view", "text", "DOC:guide"),
      check("main-path", "text", "/docs/guide?tab=api"),
      click("btn-back"),
      check("main-view", "text", "DOC:readme"),
      click("btn-forward"),
      check("main-view", "text", "DOC:guide"),
      check("main-layout-mounts", "text", "1"),
    ],
    {
      width: 720,
      height: 320,
      scale: 1,
      requiredCapabilities: [
        "pixels",
        "virtual-time",
        "selectors.test-id",
        "input.pointer",
        "tree.inspect",
      ],
    },
  );
});
