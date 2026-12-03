import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import path from "node:path";
import { after, before, test } from "node:test";
import {
  buildFixtureApp,
  createTempWorkspace,
  functionalProfile,
  getNode as get,
  readPng as pngRgba,
  readTree as tree,
  runScenario,
} from "./harness.mjs";

const DIALOG_SOURCE = `
import { Show, createSignal, lockScroll, mountStylesheet, renderApp } from "@hewel/zgui";
import type { NativeNode } from "@hewel/zgui";
import {
  Button, Dialog, DialogClose, DialogContent, DialogDescription, DialogFooter,
  DialogHeader, DialogTitle, DialogTrigger, Input, ThemeProvider,
} from "@hewel/zgui/components";
export const hostApiVersion = 1;
const css = \`:root { display: block; overflow-y: scroll; background-color: var(--zui-color-background); color: var(--zui-color-foreground); }
.d-page { width: 100%; height: 2400px; padding: 240px 24px 24px; gap: 160px; background-color: var(--zui-color-background); color: var(--zui-color-foreground); font-size: 14px; }
.d-tools { position: fixed; left: 12px; top: 12px; width: 200px; padding: 12px; gap: 6px; background-color: var(--zui-color-background); color: var(--zui-color-foreground); font-size: 14px; }\`;
function RawLock() {
  const [n, setN] = createSignal<NativeNode | null>(null);
  lockScroll(n);
  return <box testId="raw-lease" ref={setN} />;
}
function Body(p: { remove: () => void; theme: () => void; policy: boolean; togglePolicy: () => void }) {
  const [count, setCount] = createSignal(0);
  return (
    <>
      <DialogHeader><DialogTitle>Rename project</DialogTitle><DialogDescription>Choose a name.</DialogDescription></DialogHeader>
      <Input testId="name" label="Project name" defaultValue="Alpha" />
      <Button testId="counter" variant="secondary" onClick={() => setCount(n => n + 1)}><text>{\`Count \${count()}\`}</text></Button>
      <scroll testId="inner-scroll" tabIndex={-1} style="height: 96px; flex-shrink: 0; overflow: auto; border: 1px solid var(--zui-color-border)">
        <column testId="inner-content" style="height: 600px; padding: 12px; gap: 90px"><text>First</text><text>Second</text><text>Third</text><text>Final</text></column>
      </scroll>
      <row style={{ gap: "8px" }}>
        <Button testId="policy" size="sm" variant="outline" onClick={p.togglePolicy}><text>{p.policy ? "Lock" : "Allow"}</text></Button>
        <Button testId="theme" size="sm" variant="outline" onClick={p.theme}>Theme</Button>
        <Button testId="remove" size="sm" variant="outline" onClick={p.remove}>Remove</Button>
      </row>
      <Dialog>
        <DialogTrigger testId="nested-open" variant="outline">Confirm change</DialogTrigger>
        <DialogContent testId="nested-surface" style={{ "max-width": "340px" }}>
          <DialogHeader><DialogTitle>Confirm change</DialogTitle><DialogDescription>Review name.</DialogDescription></DialogHeader>
          <Input testId="nested-name" label="Confirmation" defaultValue="Confirmed" />
          <DialogFooter><DialogClose testId="nested-close">Back</DialogClose></DialogFooter>
        </DialogContent>
      </Dialog>
      <DialogFooter><DialogClose testId="cancel" variant="outline">Cancel</DialogClose><DialogClose testId="save">Save</DialogClose></DialogFooter>
    </>
  );
}
export function mount(root: NativeNode) {
  return renderApp(() => {
    mountStylesheet("dialog-fixture", css);
    const [source, setSource] = createSignal(true);
    const [open, setOpen] = createSignal(false);
    const [dark, setDark] = createSignal(false);
    const [policy, setPolicy] = createSignal(true);
    const [rawLock, setRawLock] = createSignal(false);
    const [bg, setBg] = createSignal(0);
    return (
      <ThemeProvider scheme="light">
        <column testId="page" class="d-page"><text>One</text><text>Two</text><text>Three</text><text>Four</text></column>
        <column class="d-tools">
          <Button testId="background" variant="outline" onClick={() => setBg(n => n + 1)}>Background</Button>
          <Button testId="raw-lock" variant="outline" onClick={() => setRawLock(v => !v)}>Raw lock</Button>
          <Button testId="source-toggle" variant="outline" onClick={() => setSource(v => !v)}>Toggle source</Button>
          <Show when={rawLock()}><RawLock /></Show>
          <Show when={source()}>
            <ThemeProvider scheme={dark() ? "dark" : "light"}>
              <Dialog open={open()} onOpenChange={setOpen}>
                <DialogTrigger testId="launch">Rename project</DialogTrigger>
                <DialogContent testId="surface" dismissOnOutsidePress={policy()} dismissOnEscape={policy()}>
                  <Body remove={() => setSource(false)} theme={() => setDark(v => !v)} policy={policy()} togglePolicy={() => setPolicy(v => !v)} />
                </DialogContent>
              </Dialog>
            </ThemeProvider>
          </Show>
          <Button testId="after" variant="ghost">After source</Button>
          <text testId="requested">{open() ? "open" : "closed"}</text>
          <text testId="background-count">{String(bg())}</text>
        </column>
      </ThemeProvider>
    );
  }, root);
}
`;

const DIALOG_INITIAL_SOURCE = `
import { renderApp } from "@hewel/zgui";
import type { NativeNode } from "@hewel/zgui";
import { Dialog, DialogClose, DialogContent, DialogTitle, DialogTrigger, Input, ThemeProvider } from "@hewel/zgui/components";
export const hostApiVersion = 1;
export function mount(root: NativeNode) {
  return renderApp(() => (
    <ThemeProvider scheme="light">
      <Dialog defaultOpen>
        <DialogTrigger testId="init-launch">Outer</DialogTrigger>
        <DialogContent testId="init-outer" dismissControl={false}>
          <DialogTitle>Outer</DialogTitle>
          <Input testId="init-name" label="Outer input" />
          <Dialog defaultOpen>
            <DialogTrigger testId="init-inner-trigger">Inner</DialogTrigger>
            <DialogContent testId="init-inner" dismissControl={false} style={{ "max-width": "340px" }}>
              <DialogTitle>Inner</DialogTitle>
              <Input testId="init-inner-name" label="Inner input" />
              <DialogClose testId="init-inner-close">Back</DialogClose>
            </DialogContent>
          </Dialog>
          <DialogClose testId="init-outer-close">Close outer</DialogClose>
        </DialogContent>
      </Dialog>
    </ThemeProvider>
  ), root);
}
`;

const PORTAL_DISMISS_PRESENCE_SOURCE = `
import { Portal, Show, createContext, createEffect, createSignal, mountStylesheet, registerDismissLayer, renderApp, trapFocus, untrack, useContext } from "@hewel/zgui";
import type { NativeChild, NativeDismissReason, NativeNode } from "@hewel/zgui";
import { Button, Popover, PopoverContent, PopoverTrigger, ThemeProvider } from "@hewel/zgui/components";
export const hostApiVersion = 1;
const Ctx = createContext("missing");
const pBtn = { width: "120px", height: "28px", padding: "4px", background: "#374151", color: "#ffffff" };
const css = \`
.zui-surface.presence { width: 260px; height: 110px; padding: 10px; gap: 6px; background-color: #bbf7d0; opacity: 1; }
.zui-surface.presence[data-mode="none"], .zui-surface.presence[data-mode="none"][data-state="closed"] { animation: none; }
.zui-surface.presence[data-mode="animated"][data-state="open"] { animation: p-in 80ms linear both; }
.zui-surface.presence[data-mode="animated"][data-state="closed"] { animation: p-out 180ms linear both; }
.zui-surface.presence[data-mode="zero"][data-state="open"] { animation: none; }
.zui-surface.presence[data-mode="zero"][data-state="closed"] { animation: p-out 0s both; }
.zui-surface.presence[data-mode="forever"][data-state="open"] { animation: none; }
.zui-surface.presence[data-mode="forever"][data-state="closed"] { animation: p-out 2s linear infinite; }
@keyframes p-in { from { opacity: 0; } to { opacity: 1; } }
@keyframes p-out { from { opacity: 1; } to { opacity: 0; } }\`;
function BandBtn(p: { kind: string; hit: (k: string) => void }) {
  const ctx = useContext(Ctx);
  const [n, setN] = createSignal(0);
  return (
    <Button testId={p.kind} style="position: absolute; left: 300px; top: 40px; width: 160px; height: 68px" onClick={() => { setN(v => v + 1); p.hit(p.kind); }}>
      <text>{p.kind} {ctx} {n()}</text>
    </Button>
  );
}
function DismissSurface(p: {
  name: string; x: number; exclude: NativeNode; locked?: boolean; leaving?: boolean;
  dismiss: (r: NativeDismissReason) => void; unhandled: () => void; children?: NativeChild;
}) {
  const [node, setNode] = createSignal<NativeNode | null>(null);
  const opts = () => ({ layer: "modal" as const, exclude: p.exclude, dismissOnOutsidePress: !p.locked, dismissOnEscape: !p.locked, leaving: p.leaving ?? false });
  const lease = registerDismissLayer(node, untrack(() => p.dismiss), opts());
  createEffect(opts, next => lease.update(next));
  trapFocus(node);
  return (
    <column ref={setNode} testId={p.name} onKeyDown={e => { if (e.key === "Escape") p.unhandled(); }}
      style={\`position: absolute; left: \${p.x}px; top: 150px; width: 210px; padding: 10px; gap: 6px; background-color: \${p.name === "lower" ? "#e0f2fe" : "#fef3c7"}; color: #18181b\`}>
      <text testId={\`\${p.name}-state\`}>{p.leaving ? "leaving" : "open"}</text>
      {p.children}
    </column>
  );
}
export function mount(root: NativeNode) {
  return renderApp(() => {
    mountStylesheet("pdp-fixture", css);
    const [top, setTop] = createSignal(true);
    const [lastHit, setLastHit] = createSignal("none");
    const [bubbles, setBubbles] = createSignal(0);
    const [lower, setLower] = createSignal(false);
    const [upper, setUpper] = createSignal(false);
    const [locked, setLocked] = createSignal(false);
    const [leaving, setLeaving] = createSignal(false);
    const [lastDismiss, setLastDismiss] = createSignal("none");
    const [dismisses, setDismisses] = createSignal(0);
    const [outsideHits, setOutsideHits] = createSignal(0);
    const [unhandled, setUnhandled] = createSignal(0);
    const [pOpen, setPOpen] = createSignal(false);
    const [pMode, setPMode] = createSignal("animated");
    let launch!: NativeNode;
    let trigger!: NativeNode;
    const report = (name: string, r: NativeDismissReason) => { setLastDismiss(\`\${name}:\${r}\`); setDismisses(v => v + 1); };
    const leaked = () => setUnhandled(v => v + 1);
    return (
      <ThemeProvider scheme="light">
        <Ctx value="kept">
          <column onKeyDown={e => { if (e.key === "Escape") leaked(); }} style={{ width: "230px", padding: "10px", gap: "6px", "background-color": "var(--zui-color-background)", color: "var(--zui-color-foreground)" }}>
            <Button testId="toggle-top" onClick={() => setTop(v => !v)}>Toggle toast</Button>
            <Button ref={n => { launch = n; }} testId="launch" onClick={() => { setUpper(false); setLocked(false); setLeaving(false); setLower(v => !v); }}>Toggle lower</Button>
            <Button testId="outside" onClick={() => setOutsideHits(v => v + 1)}>Outside</Button>
            <row style={{ gap: "8px" }}><text testId="last-hit">{lastHit()}</text><text testId="bubbles">{bubbles()}</text><text testId="outside-hits">{outsideHits()}</text></row>
            <row style={{ gap: "8px" }}><text testId="last-dismiss">{lastDismiss()}</text><text testId="dismisses">{dismisses()}</text><text testId="unhandled">{unhandled()}</text></row>
            <box testId="source" onClick={() => setBubbles(n => n + 1)} style="position: relative; width: 120px; height: 50px; overflow: hidden; transform: translate(10px, 10px); background-color: var(--zui-color-muted)">
              <text>Clipped</text>
              <Show when={top()}><Portal layer="toast"><BandBtn kind="toast" hit={setLastHit} /></Portal></Show>
              <Portal layer="modal"><BandBtn kind="modal" hit={setLastHit} /></Portal>
              <Show when={lower()}>
                <Portal layer="modal">
                  <DismissSurface name="lower" x={260} exclude={launch} unhandled={leaked} dismiss={r => { report("lower", r); setLower(false); setUpper(false); }}>
                    <Button testId="lower-first">Lower first</Button>
                    <Button ref={n => { trigger = n; }} testId="upper-open" onClick={() => { setLocked(false); setLeaving(false); setUpper(v => !v); }}>Toggle upper</Button>
                    <Show when={upper()}>
                      <Portal layer="modal">
                        <DismissSurface name="upper" x={500} exclude={trigger} locked={locked()} leaving={leaving()} unhandled={leaked}
                          dismiss={r => { report("upper", r); if (r === "escape") setLeaving(true); else setUpper(false); }}>
                          <Button testId="upper-first">Upper first</Button>
                          <Button testId="upper-lock" onClick={() => setLocked(v => !v)}><text>{locked() ? "Unlock" : "Lock"}</text></Button>
                        </DismissSurface>
                      </Portal>
                    </Show>
                  </DismissSurface>
                </Portal>
              </Show>
            </box>
          </column>
          <column style="position: fixed; left: 12px; top: 370px; width: 740px; padding: 6px; gap: 6px; background-color: #ffffff; color: #18181b; font-size: 14px">
            <row style={{ gap: "6px" }}>
              <Button testId="p-open" style={pBtn} onClick={() => setPOpen(true)}>Open</Button>
              <Button testId="p-close" style={pBtn} onClick={() => setPOpen(false)}>Close</Button>
              <Button testId="p-animated" style={pBtn} onClick={() => setPMode("animated")}>Animated</Button>
              <Button testId="p-none" style={pBtn} onClick={() => setPMode("none")}>None</Button>
              <Button testId="p-zero" style={pBtn} onClick={() => setPMode("zero")}>Zero</Button>
              <Button testId="p-forever" style={pBtn} onClick={() => setPMode("forever")}>Forever</Button>
            </row>
            <Popover open={pOpen()}>
              <PopoverTrigger testId="p-anchor" style={{ width: "80px", height: "24px" }}>Anchor</PopoverTrigger>
              <PopoverContent testId="p-surface" class="presence" data-mode={pMode()} placement={{ side: "bottom", align: "start" }} dismissOnOutsidePress={false} dismissOnEscape={false}>
                <text testId="p-state">{pOpen() ? "open" : "closed"}</text>
              </PopoverContent>
            </Popover>
          </column>
        </Ctx>
      </ThemeProvider>
    );
  }, root);
}
`;

const POPOVER_GEO_SIDES_SOURCE = `
import { createSignal, mountStylesheet, renderApp } from "@hewel/zgui";
import type { NativeNode } from "@hewel/zgui";
import { Button, Input, Popover, PopoverClose, PopoverContent, PopoverHeader, PopoverTitle, PopoverTrigger, Popper, ThemeProvider } from "@hewel/zgui/components";
export const hostApiVersion = 1;
const css = \`:root { background-color: #ffffff; color: #111827; font-size: 14px; }
.pg-page { position: fixed; inset: 0; background-color: #ffffff; color: #111827; }
.pg-cap-anchor { position: fixed; left: 320px; bottom: 12px; width: 80px; height: 32px; }
.pg-size-anchor { position: fixed; left: 40.2px; top: 40.2px; width: 100.2px; height: 20.2px; background: #374151; }
.pg-sized { width: var(--zui-popper-anchor-width); height: var(--zui-popper-anchor-width); background: #0f766e; }\`;
export function mount(root: NativeNode) {
  return renderApp(() => {
    mountStylesheet("popover-geo-fixture", css);
    const [anchor, setAnchor] = createSignal<NativeNode | null>(null);
    const [flipped, setFlipped] = createSignal(false);
    return (
      <ThemeProvider scheme="light">
        <box class="pg-page" />
        <box testId="size-anchor" class="pg-size-anchor" ref={setAnchor} />
        <Popper anchor={anchor()}><box testId="sized" class="pg-sized" /></Popper>
        <Popover defaultOpen>
          <PopoverTrigger testId="cap-anchor" class="pg-cap-anchor">Details</PopoverTrigger>
          <PopoverContent testId="cap-surface" dismissOnOutsidePress={false} style="width: 190px; height: 700px; gap: 8px">
            <column style="flex-shrink: 0; gap: 8px">
              <PopoverTitle>Geometry</PopoverTitle>
              <Input testId="cap-input" label="Measurement" defaultValue="Measured" />
              <column testId="tall-content" style="height: 1000px; flex-shrink: 0; gap: 180px">
                <text>First</text><text>Second</text><text>Third</text><PopoverClose testId="cap-close">Close</PopoverClose>
              </column>
            </column>
          </PopoverContent>
        </Popover>
        <Popover defaultOpen>
          <PopoverTrigger testId="left-anchor" style="position: fixed; left: 20px; top: 240px; width: 80px; height: 36px">Left</PopoverTrigger>
          <PopoverContent testId="right-surface" placement={{ side: "right", align: "start" }} offset={6} dismissOnOutsidePress={false} style="width: 140px; gap: 6px">
            <PopoverHeader><PopoverTitle>Right</PopoverTitle></PopoverHeader>
          </PopoverContent>
        </Popover>
        <Popover defaultOpen>
          <PopoverTrigger testId="right-anchor" style="position: fixed; right: 20px; top: 240px; width: 80px; height: 36px">Right</PopoverTrigger>
          <PopoverContent testId="left-surface" placement={{ side: flipped() ? "right" : "left", align: "end" }} offset={10} dismissOnOutsidePress={false} style="width: 160px; gap: 6px">
            <PopoverHeader><PopoverTitle>Left</PopoverTitle></PopoverHeader>
            <Button testId="flip" size="sm" onClick={() => setFlipped(true)}>Flip</Button>
            <text testId="requested-side">{flipped() ? "right" : "left"}</text>
          </PopoverContent>
        </Popover>
      </ThemeProvider>
    );
  }, root);
}
`;

const POPOVER_TRACKING_SOURCE = `
import { createSignal, mountStylesheet, renderApp } from "@hewel/zgui";
import type { NativeNode } from "@hewel/zgui";
import { Button, Input, Popover, PopoverClose, PopoverContent, PopoverHeader, PopoverTitle, PopoverTrigger, ThemeProvider } from "@hewel/zgui/components";
export const hostApiVersion = 1;
const css = \`:root { display: block; padding: 0; overflow-y: scroll; background-color: var(--zui-color-background); color: var(--zui-color-foreground); font-size: 14px; }
.pt-page { position: relative; width: 100%; height: 1800px; padding: 280px 24px 24px; gap: 220px; background-color: var(--zui-color-background); color: var(--zui-color-foreground); }
.pt-tools { position: fixed; left: 12px; top: 12px; width: 200px; padding: 12px; gap: 8px; background-color: var(--zui-color-background); color: var(--zui-color-foreground); }
.pt-scope { position: absolute; left: 440px; top: 420px; width: 128px; height: 44px; padding: 4px; overflow: hidden; }\`;
export function mount(root: NativeNode) {
  return renderApp(() => {
    mountStylesheet("popover-track-fixture", css);
    const [open, setOpen] = createSignal(false);
    const [moved, setMoved] = createSignal(false);
    const [bg, setBg] = createSignal(0);
    const [ends, setEnds] = createSignal(0);
    return (
      <ThemeProvider scheme="light">
        <column testId="page" class="pt-page">
          <text>One</text><text>Two</text><text>Three</text>
          <box testId="anchor-scope" class="pt-scope" style={moved() ? "transform: translate(30px, -20px)" : "transform: translate(0px, 0px)"}>
            <Popover open={open()} onOpenChange={setOpen}>
              <PopoverTrigger testId="launch" style="width: 120px; height: 36px">Edit item</PopoverTrigger>
              <PopoverContent testId="surface" placement={{ side: "top", align: "center" }} style="gap: 8px"
                onAnimationEnd={e => { if (e.target === e.currentTarget) setEnds(n => n + 1); }}>
                <PopoverHeader><PopoverTitle testId="title">Dimensions</PopoverTitle></PopoverHeader>
                <Input testId="name" label="Item name" defaultValue="Alpha" />
                <Button testId="move" size="sm" variant="outline" onClick={() => setMoved(v => !v)}>Move anchor</Button>
                <PopoverClose testId="cancel" variant="outline">Done</PopoverClose>
              </PopoverContent>
            </Popover>
          </box>
        </column>
        <column class="pt-tools">
          <Button testId="background" variant="outline" onClick={() => setBg(n => n + 1)}>Background</Button>
          <text testId="background-count">{String(bg())}</text>
          <text testId="ends">{String(ends())}</text>
        </column>
      </ThemeProvider>
    );
  }, root);
}
`;

const POPOVER_INITIAL_SOURCE = `
import { renderApp } from "@hewel/zgui";
import type { NativeNode } from "@hewel/zgui";
import { Dialog, DialogClose, DialogContent, DialogTitle, DialogTrigger, Input, Popover, PopoverClose, PopoverContent, PopoverHeader, PopoverTitle, PopoverTrigger, ThemeProvider } from "@hewel/zgui/components";
export const hostApiVersion = 1;
export function mount(root: NativeNode) {
  return renderApp(() => (
    <ThemeProvider scheme="light">
      <Dialog defaultOpen>
        <DialogTrigger testId="dialog-launch">Edit</DialogTrigger>
        <DialogContent testId="dialog" dismissControl={false} style="width: 360px; gap: 8px">
          <DialogTitle>Dialog</DialogTitle>
          <Input testId="dialog-name" label="Dialog name" defaultValue="Dialog" />
          <Popover defaultOpen>
            <PopoverTrigger testId="outer-trigger">Item details</PopoverTrigger>
            <PopoverContent testId="outer" style="gap: 8px">
              <PopoverHeader><PopoverTitle>Item details</PopoverTitle></PopoverHeader>
              <Input testId="outer-name" label="Outer" defaultValue="Outer" />
              <Popover defaultOpen>
                <PopoverTrigger testId="inner-trigger">Nested details</PopoverTrigger>
                <PopoverContent testId="inner" style="gap: 8px">
                  <PopoverHeader><PopoverTitle>Nested details</PopoverTitle></PopoverHeader>
                  <Input testId="inner-name" label="Inner" defaultValue="Inner" />
                  <PopoverClose testId="inner-close">Back</PopoverClose>
                </PopoverContent>
              </Popover>
              <PopoverClose testId="outer-close">Close</PopoverClose>
            </PopoverContent>
          </Popover>
          <DialogClose testId="dialog-close">Close dialog</DialogClose>
        </DialogContent>
      </Dialog>
    </ThemeProvider>
  ), root);
}
`;

const HOVER_MAIN_SOURCE = `
import { Show, createSignal, focus, renderApp } from "@hewel/zgui";
import type { NativeNode } from "@hewel/zgui";
import { Button, HoverCard, HoverCardContent, HoverCardTrigger, ThemeProvider, Tooltip, TooltipContent, TooltipProvider, TooltipTrigger } from "@hewel/zgui/components";
export const hostApiVersion = 1;
export function mount(root: NativeNode) {
  return renderApp(() => {
    const [alive, setAlive] = createSignal(true);
    const [bOpen, setBOpen] = createSignal(false);
    const [cardOpen, setCardOpen] = createSignal(false);
    let first!: NativeNode;
    let cardMounts = 0;
    function CardBody() {
      const n = ++cardMounts;
      return <text testId="card-value">Preview {n}</text>;
    }
    return (
      <ThemeProvider scheme="light">
        <box style="position: fixed; inset: 0; background-color: var(--zui-color-background); color: var(--zui-color-foreground)"
          onKeyDown={e => { if (e.key === "Delete") setAlive(v => !v); }}>
          <Button testId="outside" style="position: fixed; left: 20px; top: 20px; width: 120px">Outside</Button>
          <Button testId="program" style="position: fixed; left: 160px; top: 20px; width: 140px" disabled={!alive()} onClick={() => focus(first)}>Focus first</Button>
          <text testId="b-state" style="position: fixed; left: 20px; top: 80px">{bOpen() ? "open" : "closed"}</text>
          <text testId="card-state" style="position: fixed; left: 160px; top: 80px">{cardOpen() ? "open" : "closed"}</text>
          <TooltipProvider delay={200} closeDelay={120}>
            <Show when={alive()}>
              <Tooltip>
                <TooltipTrigger testId="a-trigger" style="position: fixed; left: 100px; top: 200px; width: 100px; height: 36px">
                  <Button testId="a-button" ref={n => { first = n; }} style="width: 100px; height: 36px">First</Button>
                </TooltipTrigger>
                <TooltipContent testId="a-surface" offset={0} style="width: 160px"><text>Alpha</text></TooltipContent>
              </Tooltip>
            </Show>
            <Tooltip onOpenChange={setBOpen}>
              <TooltipTrigger testId="b-trigger" style="position: fixed; left: 280px; top: 200px; width: 100px; height: 36px">
                <Button testId="b-button" style="width: 100px; height: 36px">Second</Button>
              </TooltipTrigger>
              <TooltipContent testId="b-surface" style="width: 160px"><text>Beta</text></TooltipContent>
            </Tooltip>
          </TooltipProvider>
          <Button testId="card-before" style="position: fixed; left: 340px; top: 20px">Before</Button>
          <HoverCard onOpenChange={setCardOpen}>
            <HoverCardTrigger testId="card-trigger" style="position: fixed; left: 100px; top: 360px; width: 160px; height: 36px"><text>Profile preview</text></HoverCardTrigger>
            <HoverCardContent testId="card" ariaLabel="Profile preview" style="width: 240px"><CardBody /></HoverCardContent>
          </HoverCard>
          <Button testId="card-after" style="position: fixed; left: 460px; top: 20px">After</Button>
        </box>
      </ThemeProvider>
    );
  }, root);
}
`;

const HOVER_GEO_SOURCE = `
import { createSignal, renderApp } from "@hewel/zgui";
import type { NativeNode } from "@hewel/zgui";
import { Button, ThemeProvider, Tooltip, TooltipArrow, TooltipContent, TooltipTrigger } from "@hewel/zgui/components";
import type { PopperSide } from "@hewel/zgui/components";
export const hostApiVersion = 1;
function Hint(p: { id: string; x: number; y: number; side: PopperSide }) {
  return (
    <Tooltip defaultOpen>
      <TooltipTrigger testId={p.id + "-anchor"} style={\`position: fixed; left: \${p.x}px; top: \${p.y}px; width: 100px; height: 36px\`}>
        <Button style="width: 100px; height: 36px">{p.id}</Button>
      </TooltipTrigger>
      <TooltipContent testId={p.id + "-surface"} arrow={false} offset={(10 * Math.SQRT2) / 2 + 3} placement={{ side: p.side, align: "center" }} style="width: 160px">
        <text>{p.id} hint</text><TooltipArrow testId={p.id + "-arrow"} />
      </TooltipContent>
    </Tooltip>
  );
}
export function mount(root: NativeNode) {
  return renderApp(() => {
    const [dark, setDark] = createSignal(false);
    return (
      <ThemeProvider scheme={dark() ? "dark" : "light"}>
        <box style="position: fixed; inset: 0; background-color: var(--zui-color-background); color: var(--zui-color-foreground)">
          <Hint id="flipped" x={20} y={20} side="top" />
          <Hint id="top" x={300} y={220} side="top" />
          <Hint id="left" x={260} y={380} side="left" />
          <Hint id="right" x={500} y={380} side="right" />
          <Button testId="theme" style="position: fixed; left: 20px; top: 520px" onClick={() => setDark(v => !v)}>Theme</Button>
        </box>
      </ThemeProvider>
    );
  }, root);
}
`;

const HOVER_INITIAL_SOURCE = `
import { renderApp } from "@hewel/zgui";
import type { NativeNode } from "@hewel/zgui";
import { Button, Dialog, DialogClose, DialogContent, DialogTitle, DialogTrigger, HoverCard, HoverCardContent, HoverCardTrigger, ThemeProvider, Tooltip, TooltipContent, TooltipTrigger } from "@hewel/zgui/components";
export const hostApiVersion = 1;
export function mount(root: NativeNode) {
  return renderApp(() => (
    <ThemeProvider scheme="light">
      <box style="position: fixed; inset: 0; background-color: var(--zui-color-background); color: var(--zui-color-foreground)">
        <Dialog defaultOpen>
          <DialogTrigger testId="dialog-trigger">Open</DialogTrigger>
          <DialogContent testId="dialog" dismissControl={false} style="width: 440px">
            <DialogTitle>Hover surfaces</DialogTitle>
            <Tooltip defaultOpen>
              <TooltipTrigger testId="tip-trigger"><Button testId="tip-button">Tooltip</Button></TooltipTrigger>
              <TooltipContent testId="tip">Tooltip preview</TooltipContent>
            </Tooltip>
            <HoverCard defaultOpen>
              <HoverCardTrigger testId="card-trigger">Card trigger</HoverCardTrigger>
              <HoverCardContent testId="card" ariaLabel="Card preview">Card preview</HoverCardContent>
            </HoverCard>
            <DialogClose testId="close">Close</DialogClose>
          </DialogContent>
        </Dialog>
      </box>
    </ThemeProvider>
  ), root);
}
`;

const INERT_EXIT_SOURCE = `
import { Show, createSignal, createSpring, focus, renderApp, startInternalDrag } from "@hewel/zgui";
import type { NativeNode } from "@hewel/zgui";
import { createDelayed, createRetainedPresence } from "@hewel/zgui/primitives";
export const hostApiVersion = 1;
export function mount(root: NativeNode): () => void {
  return renderApp(() => {
    const [payload, setPayload] = createSignal<{ readonly label: string } | null>({ label: "Panel" });
    const [lowerClicks, setLowerClicks] = createSignal(0);
    const [panelClicks, setPanelClicks] = createSignal(0);
    const [panelBlurs, setPanelBlurs] = createSignal(0);
    const [dragInert, setDragInert] = createSignal(false);
    const [dragEndReason, setDragEndReason] = createSignal("none");
    const [dropCount, setDropCount] = createSignal(0);
    const armDragInert = createDelayed();
    const progress = createSpring(() => (payload() ? 1 : 0), { initial: 1, stiffness: 180, damping: 24, precision: 0.01 });
    const presence = createRetainedPresence(payload, { settled: progress.settled });
    let panelBtn: NativeNode | undefined;
    let dragSourceNode: NativeNode | undefined;
    return (
      <box style="position: relative; width: 380px; height: 260px; padding: 8px;">
        <row style="gap: 6px; margin-bottom: 8px;">
          <control testId="btn-focus-panel" style="width: 72px; height: 28px;" onClick={() => { if (panelBtn) focus(panelBtn); }}><text>Focus</text></control>
          <control testId="btn-close" style="width: 72px; height: 28px;" onClick={() => setPayload(null)}><text>Close</text></control>
          <control testId="btn-open" style="width: 72px; height: 28px;" onClick={() => setPayload({ label: "Panel" })}><text>Open</text></control>
        </row>
        <box style="position: relative; width: 220px; height: 70px;">
          <control testId="lower-btn" style="position: absolute; left: 0px; top: 0px; width: 200px; height: 60px; background-color: #2563eb;" onClick={() => setLowerClicks(c => c + 1)}><text>Lower</text></control>
          <Show when={presence.mounted()}>
            <box testId="exiting-panel" inert={!presence.present()} style={{ position: "absolute", left: "0px", top: "0px", width: "200px", height: "60px", backgroundColor: "#dc2626", opacity: String(Math.max(0.05, Math.min(1, progress()))) }}>
              <control testId="panel-btn" ref={el => { panelBtn = el; }} style="width: 180px; height: 48px;" onClick={() => setPanelClicks(c => c + 1)} onBlur={() => setPanelBlurs(n => n + 1)}>
                <text>{presence.value()?.label ?? ""}</text>
              </control>
            </box>
          </Show>
        </box>
        <row style="margin-top: 12px; gap: 12px;">
          <box testId="drag-host" inert={dragInert()}>
            <control testId="drag-source" ref={el => { dragSourceNode = el; }} style="width: 90px; height: 36px; background-color: #059669;"
              onPointerDown={() => {
                if (!dragSourceNode) return;
                startInternalDrag(dragSourceNode, {
                  types: ["text/plain"], payload: "item-1",
                  onEnd: res => setDragEndReason(\`\${res.dropped ? "drop" : "cancel"}:\${res.reason}\`),
                });
                armDragInert.after(40, () => setDragInert(true));
              }}><text>DragMe</text></control>
          </box>
          <box testId="drop-target" style="width: 110px; height: 36px; background-color: #7c3aed;" onDragOver={ev => ev.accept("move")} onDrop={() => setDropCount(n => n + 1)}><text>DropHere</text></box>
        </row>
        <row style="margin-top: 8px; gap: 8px;">
          <text testId="readout-lower">{String(lowerClicks())}</text>
          <text testId="readout-panel">{String(panelClicks())}</text>
          <text testId="readout-blur">{String(panelBlurs())}</text>
          <text testId="readout-settled">{String(progress.settled())}</text>
          <text testId="readout-drag">{dragEndReason()}</text>
          <text testId="readout-drop">{String(dropCount())}</text>
        </row>
      </box>
    );
  }, root);
}
`;

const FIXTURES = {
  dialog: DIALOG_SOURCE,
  dialogInitial: DIALOG_INITIAL_SOURCE,
  pdp: PORTAL_DISMISS_PRESENCE_SOURCE,
  popoverGeo: POPOVER_GEO_SIDES_SOURCE,
  popoverTrack: POPOVER_TRACKING_SOURCE,
  popoverInitial: POPOVER_INITIAL_SOURCE,
  hoverMain: HOVER_MAIN_SOURCE,
  hoverGeo: HOVER_GEO_SOURCE,
  hoverInitial: HOVER_INITIAL_SOURCE,
  inertExit: INERT_EXIT_SOURCE,
};

let temp;
const bundles = {};
before(async () => {
  temp = await createTempWorkspace("preview-overlays-focus-");
  for (const [k, src] of Object.entries(FIXTURES)) {
    const slug = k.replace(/[A-Z]/g, c => `-${c.toLowerCase()}`);
    bundles[k] = await buildFixtureApp(path.join(temp.dir, `app-${slug}`), `ov-${slug}`, src, {
      rawSource: true,
    });
  }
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
const clickAt = (x, y) => ({
  id: id(),
  op: "pointer.click",
  surface: "main",
  position: { x, y },
  button: "primary",
});
const move = (x, y) => ({ id: id(), op: "pointer.move", surface: "main", position: { x, y } });
const key = (name, modifiers) => ({
  id: id(),
  op: "key.press",
  surface: "main",
  key: name,
  ...(modifiers ? { modifiers } : {}),
});
const text = value => ({ id: id(), op: "text.commit", surface: "main", text: value });
const wheelTarget = (testId, dy = 3, unit = "lines") => ({
  id: id(),
  op: "wheel",
  target: { surface: "main", testId },
  delta: { x: 0, y: dy, unit },
});
const wheelAt = (x, y, dy, phase) => ({
  id: id(),
  op: "wheel",
  surface: "main",
  position: { x, y },
  delta: { x: 0, y: dy, unit: "pixels" },
  ...(phase ? { phase } : {}),
});
const check = (testId, property, equals) => ({
  id: id(),
  op: "assert",
  target: { surface: "main", testId },
  check: { property, equals },
});
const cap = (captureId, requiredFrameTimeUs) => ({
  id: id(),
  op: "capture",
  captureId,
  ...(requiredFrameTimeUs === undefined ? {} : { requiredFrameTimeUs }),
});
const adv = byMs => ({ id: id(), op: "clock.advance", byMs });
const resize = (width, height) => ({
  id: id(),
  op: "surface.resize",
  surface: "main",
  width,
  height,
});
const scaleTo = scale => ({ id: id(), op: "surface.scale", surface: "main", scale });

const contains = (b, x, y) => x >= b.x && x < b.x + b.width && y >= b.y && y < b.y + b.height;
const parentOf = (t, testId) => {
  const parent = t.nodes.find(n => n.token === get(t, testId).parent);
  assert.ok(parent?.boundsLogical, `missing parent for ${testId}`);
  return parent;
};
const BASE_CAPS = [
  "pixels",
  "virtual-time",
  "selectors.test-id",
  "input.pointer",
  "input.keyboard",
  "tree.inspect",
];
const run = (variant, name, steps, { caps = BASE_CAPS, ...extra } = {}) =>
  runScenario({
    projectDir: temp.dir,
    bundle: bundles[variant],
    name,
    id: `ov-${name}`,
    requiredCapabilities: caps,
    steps,
    ...extra,
  });

test(
  "modal Dialog lifecycle, focus trap/nesting, ScrollLock + elastic/wheel precision, resize, theme swap, and initial nested dialogs",
  { timeout: 60000 },
  async () => {
    const caps = [...BASE_CAPS, "input.text", "input.wheel", "surface.resize"];
    const mainRes = await run(
      "dialog",
      "dialog-main",
      [
        // Elastic overscroll freeze/thaw + exact wheel phases/timestamps/device-scale precision
        cap("initial", 0),
        wheelAt(200, 500, 0, "started"),
        adv(8),
        wheelAt(200, 500, -60, "moved"),
        cap("elastic-held"),
        click("raw-lock"),
        adv(8),
        wheelAt(200, 500, 0, "ended"),
        adv(400),
        cap("elastic-frozen"),
        click("raw-lock"),
        adv(800),
        cap("elastic-thawed"),
        wheelAt(200, 500, 0, "started"),
        adv(8),
        wheelAt(200, 500, 60, "moved"),
        adv(8),
        wheelAt(200, 500, 0, "ended"),
        cap("precision-down"),
        // Lazy mount, FocusScope trap/wrap, exit/reopen/remount
        check("surface", "exists", false),
        click("launch"),
        adv(400),
        check("name", "focused", true),
        check("surface", "role", "dialog"),
        cap("opened"),
        key("Tab", ["Shift"]),
        cap("backtab"),
        key("Tab"),
        check("name", "focused", true),
        key("Home"),
        key("End", ["Shift"]),
        text("Beta"),
        check("name", "value", "Beta"),
        click("counter"),
        check("counter", "text", "Count 1"),
        key("Escape"),
        check("surface", "exists", true),
        check("requested", "text", "closed"),
        adv(80),
        cap("leaving"),
        click("launch"),
        adv(400),
        check("name", "value", "Beta"),
        check("counter", "text", "Count 1"),
        cap("reopened"),
        key("Escape"),
        adv(400),
        check("surface", "exists", false),
        check("launch", "focused", true),
        key("Enter"),
        adv(400),
        check("name", "focused", true),
        check("name", "value", "Alpha"),
        check("counter", "text", "Count 0"),
        cap("fresh"),
        // Root scroll lock, inner scroller, theme swap, narrow resize, unlock on close
        wheelAt(760, 540, 120),
        adv(400),
        cap("locked-wheel"),
        wheelTarget("inner-scroll"),
        adv(400),
        cap("inner-scrolled"),
        click("theme"),
        adv(400),
        cap("dark"),
        resize(420, 480),
        adv(400),
        cap("narrow"),
        resize(800, 600),
        adv(400),
        click("cancel"),
        adv(400),
        wheelAt(760, 540, 120),
        adv(400),
        cap("unlocked"),
        // Scrim outside click, policy lock, nested Dialog, source remove/restore & active-exit teardown
        click("launch"),
        adv(400),
        clickAt(40, 40),
        check("background-count", "text", "0"),
        adv(400),
        check("surface", "exists", false),
        click("launch"),
        adv(400),
        click("policy"),
        key("Escape"),
        check("requested", "text", "open"),
        clickAt(40, 40),
        check("background-count", "text", "0"),
        check("surface", "exists", true),
        click("policy"),
        click("nested-open"),
        adv(400),
        check("nested-name", "focused", true),
        cap("nested"),
        key("Tab"),
        check("nested-close", "focused", true),
        key("Tab"),
        key("Tab"),
        check("nested-name", "focused", true),
        key("Escape"),
        adv(400),
        check("nested-surface", "exists", false),
        check("surface", "exists", true),
        check("nested-open", "focused", true),
        cap("parent"),
        click("nested-open"),
        adv(400),
        key("Escape"),
        key("Escape"),
        adv(400),
        check("nested-surface", "exists", false),
        check("surface", "exists", false),
        check("launch", "focused", true),
        click("launch"),
        adv(400),
        cap("before-removal"),
        click("remove"),
        check("surface", "exists", false),
        check("launch", "exists", false),
        click("source-toggle"),
        adv(400),
        check("surface", "exists", true),
        check("name", "focused", true),
        check("name", "value", "Alpha"),
        cap("restored"),
        click("nested-open"),
        adv(400),
        check("nested-name", "focused", true),
      ],
      { caps, profile: functionalProfile, assertEmptyResources: false },
    );
    for (const k of ["focusTraps", "scrollLocks", "frameCallbacks", "timers"])
      assert.equal(mainRes.result.teardown.resources[k], 0);
    const f = Object.fromEntries(
      await Promise.all(
        [
          "initial",
          "elastic-held",
          "elastic-frozen",
          "elastic-thawed",
          "precision-down",
          "opened",
          "backtab",
          "leaving",
          "reopened",
          "fresh",
          "locked-wheel",
          "inner-scrolled",
          "dark",
          "narrow",
          "unlocked",
          "nested",
          "parent",
          "before-removal",
          "restored",
        ].map(async n => [n, await tree(mainRes.out, n)]),
      ),
    );
    const pageOf = t => get(t, "page").boundsLogical;
    assert.ok(pageOf(f["elastic-held"]).y > pageOf(f.initial).y);
    assert.deepEqual(pageOf(f["elastic-frozen"]), pageOf(f["elastic-held"]));
    assert.deepEqual(pageOf(f["elastic-thawed"]), pageOf(f.initial));
    assert.ok(Math.abs(pageOf(f["precision-down"]).y - pageOf(f.initial).y + 60) <= 0.05);
    assert.deepEqual(pageOf(f.opened), pageOf(f["precision-down"]));
    assert.deepEqual(get(f.opened, "after").boundsLogical, get(f.initial, "after").boundsLogical);
    assert.deepEqual(pageOf(f["locked-wheel"]), pageOf(f.fresh));
    assert.deepEqual(pageOf(f["inner-scrolled"]), pageOf(f.fresh));
    assert.ok(
      get(f["inner-scrolled"], "inner-content").boundsLogical.y <
        get(f.fresh, "inner-content").boundsLogical.y,
    );
    assert.ok(pageOf(f.unlocked).y < pageOf(f.fresh).y);
    const rows = (await readFile(path.join(mainRes.out, "steps.jsonl"), "utf8"))
      .trim()
      .split("\n")
      .map(JSON.parse);
    const wEv = rows.filter(r => r.op === "wheel").map(r => r.result);
    assert.deepEqual(
      wEv.slice(0, 3).map(e => e.phase),
      ["started", "moved", "ended"],
    );
    assert.deepEqual(
      wEv.slice(0, 3).map(e => e.timeUs),
      [0, 8000, 16000],
    );
    assert.deepEqual(wEv[4].delta, { x: 0, y: 60, unit: "pixels" });
    assert.deepEqual(wEv[4].positionDevice, { x: 350, y: 875 });
    assert.equal(wEv[7].nativeHitVerified, true);
    for (const tid of ["surface", "name", "counter"]) {
      const tok = get(f.opened, tid).token;
      assert.equal(get(f.leaving, tid).token, tok);
      assert.equal(get(f.reopened, tid).token, tok);
      assert.notEqual(get(f.fresh, tid).token, tok);
    }
    const bf = f.backtab.nodes.filter(n => n.state?.focused === true);
    assert.equal(bf.length, 1);
    assert.equal(bf[0].role, "button");
    assert.equal(bf[0].name, "Close");
    assert.ok(
      contains(get(f.initial, "background").boundsLogical, 40, 40) &&
        !contains(get(f.opened, "surface").boundsLogical, 40, 40),
    );
    for (const tid of ["surface", "name"]) {
      assert.equal(get(f.dark, tid).token, get(f.fresh, tid).token);
      assert.equal(get(f.narrow, tid).token, get(f.fresh, tid).token);
      assert.notEqual(get(f.restored, tid).token, get(f["before-removal"], tid).token);
    }
    const nb = get(f.narrow, "surface").boundsLogical;
    assert.ok(nb.x >= -1 && nb.y >= -1 && nb.x + nb.width <= 421 && nb.y + nb.height <= 481);
    assert.equal(get(f.parent, "surface").token, get(f.nested, "surface").token);

    // Initially open nested dialogs
    const initRes = await run(
      "dialogInitial",
      "dialog-initial",
      [
        adv(400),
        check("init-outer", "exists", true),
        check("init-inner", "exists", true),
        check("init-inner-name", "focused", true),
        key("Tab"),
        check("init-inner-close", "focused", true),
        key("Tab"),
        check("init-inner-name", "focused", true),
        click("init-inner-close"),
        adv(400),
        check("init-inner", "exists", false),
        check("init-outer", "exists", true),
        click("init-outer-close"),
        adv(400),
        check("init-outer", "exists", false),
      ],
      { caps, profile: functionalProfile, assertEmptyResources: false },
    );
    assert.equal(initRes.result.teardown.resources.focusTraps, 0);
    assert.equal(initRes.result.teardown.resources.scrollLocks, 0);
  },
);

test(
  "Portal z-order/clip escape, DismissableLayer leaving-Escape fallthrough & raw FocusScope, and Presence exit deadlines",
  { timeout: 60000 },
  async () => {
    const res = await run(
      "pdp",
      "portal-dismiss-presence",
      [
        // Portal toast-vs-modal band z-order, context, overlay event routing & clip escape
        cap("initial", 0),
        check("toast", "text", "toast kept 0"),
        check("modal", "text", "modal kept 0"),
        clickAt(350, 70),
        check("last-hit", "text", "toast"),
        check("toast", "text", "toast kept 1"),
        check("modal", "text", "modal kept 0"),
        check("bubbles", "text", "0"),
        click("toggle-top"),
        check("toast", "exists", false),
        clickAt(350, 70),
        check("last-hit", "text", "modal"),
        check("modal", "text", "modal kept 1"),
        check("bubbles", "text", "0"),
        click("toggle-top"),
        check("toast", "text", "toast kept 0"),
        cap("portal-remounted"),
        // DismissableLayer + raw trapFocus wrap/restore + excluded trigger + policy lock + leaving-layer Escape fallthrough
        click("launch"),
        check("lower-first", "focused", true),
        key("Tab", ["Shift"]),
        check("upper-open", "focused", true),
        key("Tab"),
        check("lower-first", "focused", true),
        key("Tab"),
        key("Enter"),
        check("upper-first", "focused", true),
        key("Tab", ["Shift"]),
        check("upper-lock", "focused", true),
        key("Tab"),
        check("upper-first", "focused", true),
        click("upper-open"),
        check("upper", "exists", false),
        check("lower", "exists", true),
        check("dismisses", "text", "0"),
        click("upper-open"),
        check("upper-first", "focused", true),
        click("lower-first"),
        check("upper", "exists", false),
        check("lower", "exists", true),
        check("lower-first", "focused", true),
        check("last-dismiss", "text", "upper:outside-press"),
        click("outside"),
        check("lower", "exists", false),
        check("outside", "focused", true),
        check("outside-hits", "text", "1"),
        check("last-dismiss", "text", "lower:outside-press"),
        click("launch"),
        click("upper-open"),
        click("upper-lock"),
        key("Escape"),
        check("dismisses", "text", "2"),
        check("unhandled", "text", "1"),
        click("upper-lock"),
        key("Escape"),
        check("upper-state", "text", "leaving"),
        check("lower", "exists", true),
        check("last-dismiss", "text", "upper:escape"),
        key("Escape"),
        check("lower", "exists", false),
        check("upper", "exists", false),
        check("launch", "focused", true),
        check("last-dismiss", "text", "lower:escape"),
        check("unhandled", "text", "1"),
        // Presence none / zero / forever safety deadline
        check("p-surface", "exists", false),
        click("p-open"),
        adv(100),
        click("p-close"),
        adv(40),
        check("p-surface", "exists", true),
        click("p-none"),
        check("p-surface", "exists", false),
        click("p-open"),
        click("p-close"),
        adv(20),
        check("p-surface", "exists", false),
        click("p-zero"),
        click("p-open"),
        click("p-close"),
        adv(20),
        check("p-surface", "exists", false),
        click("p-forever"),
        click("p-open"),
        click("p-close"),
        adv(900),
        check("p-surface", "exists", true),
        adv(120),
        check("p-surface", "exists", false),
        // Leave both active dismissal leases and an active presence exit mounted for clean teardown
        click("p-animated"),
        click("p-open"),
        adv(100),
        click("p-close"),
        check("p-surface", "exists", true),
        click("launch"),
        click("upper-open"),
        check("upper-first", "focused", true),
      ],
      { assertEmptyResources: false },
    );
    for (const k of ["focusTraps", "timers", "frameCallbacks"])
      assert.equal(res.result.teardown.resources[k], 0);
    const pInit = await tree(res.out, "initial");
    const pRemount = await tree(res.out, "portal-remounted");
    const src = get(pInit, "source");
    for (const name of ["toast", "modal"]) {
      const b = get(pInit, name).boundsLogical;
      assert.ok(
        Math.abs(b.x - 300) <= 0.1 &&
          Math.abs(b.y - 40) <= 0.1 &&
          b.x >= src.boundsLogical.x + src.boundsLogical.width,
      );
    }
    assert.equal(get(pRemount, "modal").token, get(pInit, "modal").token);
    assert.notEqual(get(pRemount, "toast").token, get(pInit, "toast").token);
    const portals = pInit.nodes.filter(n => n.kind === "portal");
    assert.ok(portals.length > 0 && portals.every(n => n.parent === src.token));
  },
);

test(
  "Popover Popper cap/scroll/anchor-width/DPI snap, left/right flip, clip-escape pixels, scroll+transform tracking, and initial inside Dialog",
  { timeout: 60000 },
  async () => {
    const caps = [...BASE_CAPS, "input.text", "input.wheel", "surface.resize", "surface.scale"];
    const sTol = 1 / 1.75 + 0.001;

    // 1. First-paint Popper cap, scroll, anchor-width, DPI snap, left/right placement & edge flip
    const geo = await run(
      "popoverGeo",
      "popover-geo-sides",
      [
        cap("initial", 0),
        adv(400),
        check("cap-surface", "role", "dialog"),
        cap("opened"),
        click("flip"),
        check("requested-side", "text", "right"),
        adv(400),
        cap("flipped"),
        wheelTarget("cap-surface", 180, "pixels"),
        adv(400),
        cap("scrolled"),
        resize(420, 480),
        adv(400),
        cap("narrow"),
        scaleTo(2),
        adv(20),
        cap("dense"),
      ],
      { caps },
    );
    const gf = Object.fromEntries(
      await Promise.all(
        ["initial", "opened", "flipped", "scrolled", "narrow", "dense"].map(async n => [
          n,
          await tree(geo.out, n),
        ]),
      ),
    );
    for (const [name, w, h, s] of [
      ["initial", 800, 600, 1.75],
      ["opened", 800, 600, 1.75],
      ["scrolled", 800, 600, 1.75],
      ["narrow", 420, 480, 1.75],
      ["dense", 420, 480, 2],
    ]) {
      const t = gf[name],
        a = get(t, "cap-anchor").boundsLogical,
        p = parentOf(t, "cap-surface").boundsLogical,
        tol = 1 / s + 0.001;
      assert.ok(
        p.height > 100 &&
          p.height <= a.y - 12 + tol &&
          p.x >= 8 - tol &&
          p.x + p.width <= w - 8 + tol &&
          p.y >= 8 - tol &&
          p.y + p.height <= h - 8 + tol,
      );
      assert.ok(Math.abs(p.y + p.height + 4 - a.y) <= tol);
      const sq = get(t, "sized").boundsLogical,
        src = get(t, "size-anchor").boundsLogical,
        exp = Math.round(src.width * s) / s;
      assert.ok(exp > 90 && Math.abs(sq.width - exp) < 0.05 && Math.abs(sq.height - exp) < 0.05);
      const wrap = parentOf(t, "sized").boundsLogical;
      assert.ok(
        Math.abs(wrap.x * s - Math.round(wrap.x * s)) < 0.001 &&
          Math.abs(wrap.y * s - Math.round(wrap.y * s)) < 0.001 &&
          Math.abs(wrap.y - (src.y + src.height + 4)) <= tol,
      );
      for (const tid of ["cap-surface", "cap-input", "sized"])
        assert.equal(get(t, tid).token, get(gf.initial, tid).token);
    }
    assert.ok(
      get(gf.scrolled, "tall-content").boundsLogical.y <
        get(gf.opened, "tall-content").boundsLogical.y,
    );
    assert.deepEqual(
      get(gf.scrolled, "cap-anchor").boundsLogical,
      get(gf.opened, "cap-anchor").boundsLogical,
    );
    assert.notEqual(
      parentOf(gf.dense, "sized").boundsLogical.y,
      parentOf(gf.narrow, "sized").boundsLogical.y,
    );
    for (const name of ["initial", "opened", "flipped"]) {
      const la = get(gf[name], "left-anchor").boundsLogical,
        ra = get(gf[name], "right-anchor").boundsLogical;
      const toRight = parentOf(gf[name], "right-surface").boundsLogical,
        toLeft = parentOf(gf[name], "left-surface").boundsLogical;
      assert.ok(
        Math.abs(toRight.x - (la.x + la.width + 6)) <= sTol && Math.abs(toRight.y - la.y) <= sTol,
      );
      assert.ok(
        Math.abs(toLeft.x + toLeft.width + 10 - ra.x) <= sTol &&
          Math.abs(toLeft.y + toLeft.height - (ra.y + ra.height)) <= sTol,
      );
      assert.equal(get(gf[name], "left-surface").token, get(gf.initial, "left-surface").token);
    }
    assert.deepEqual(
      parentOf(gf.flipped, "left-surface").boundsLogical,
      parentOf(gf.opened, "left-surface").boundsLogical,
    );

    // 2. Clip-escape PNG pixels, onAnimationEnd, scroll+transform tracking & non-modal outside click pass-through
    const trk = await run(
      "popoverTrack",
      "popover-track",
      [
        cap("closed-initial", 0),
        click("launch"),
        adv(400),
        check("name", "focused", true),
        cap("opened"),
        wheelAt(760, 540, 80),
        adv(400),
        check("surface", "exists", true),
        cap("after-scroll"),
        click("move"),
        adv(400),
        cap("translated"),
        clickAt(40, 40),
        check("background-count", "text", "1"),
        adv(400),
        check("surface", "exists", false),
        check("background", "focused", true),
      ],
      { caps },
    );
    const [mInit, mOpen, mScroll, mMoved] = await Promise.all(
      ["closed-initial", "opened", "after-scroll", "translated"].map(n => tree(trk.out, n)),
    );
    assert.equal(get(mOpen, "surface").name, "Dimensions");
    assert.ok(Number(get(mOpen, "ends").text) > 0);
    const title = get(mOpen, "title"),
      scope = get(mOpen, "anchor-scope").boundsLogical;
    assert.ok(title.boundsLogical.y + title.boundsLogical.height < scope.y);
    const [basePng, openPng] = await Promise.all([
      pngRgba(path.join(trk.out, "captures/closed-initial.png")),
      pngRgba(path.join(trk.out, "captures/opened.png")),
    ]);
    const r = title.boundsDevice;
    let painted = 0;
    for (
      let y = Math.max(0, Math.floor(r.y));
      y < Math.min(openPng.height, Math.ceil(r.y + r.height));
      y++
    ) {
      for (
        let x = Math.max(0, Math.floor(r.x));
        x < Math.min(openPng.width, Math.ceil(r.x + r.width));
        x++
      ) {
        const o = (y * openPng.width + x) * 4;
        if (
          [0, 1, 2].every(
            c => openPng.data[o + c] < 180 && basePng.data[o + c] - openPng.data[o + c] > 30,
          )
        )
          painted += 1;
      }
    }
    assert.ok(painted >= 20, `popover title painted only ${painted}px outside clip`);
    const aOf = t => get(t, "launch").boundsLogical,
      pOf = t => parentOf(t, "surface").boundsLogical;
    assert.ok(get(mScroll, "page").boundsLogical.y < get(mInit, "page").boundsLogical.y);
    assert.ok(Math.abs(pOf(mScroll).y - pOf(mOpen).y - (aOf(mScroll).y - aOf(mOpen).y)) <= sTol);
    assert.ok(
      Math.abs(pOf(mMoved).x - pOf(mScroll).x - 30) <= sTol &&
        Math.abs(pOf(mMoved).y - pOf(mScroll).y + 20) <= sTol,
    );
    assert.equal(get(mMoved, "surface").token, get(mOpen, "surface").token);

    // 3. Initial nested Popovers inside Dialog
    const pi = await run(
      "popoverInitial",
      "popover-initial",
      [
        adv(400),
        check("dialog", "exists", true),
        check("outer", "exists", true),
        check("inner", "exists", true),
        check("inner-name", "focused", true),
        cap("nested"),
        key("Escape"),
        adv(400),
        check("inner", "exists", false),
        check("outer", "exists", true),
        cap("parent"),
        key("Tab"),
        check("outer-name", "focused", true),
        key("Tab"),
        check("inner-trigger", "focused", true),
        key("Enter"),
        adv(400),
        check("inner-name", "focused", true),
        key("Escape"),
        adv(400),
        check("inner-trigger", "focused", true),
        key("Enter"),
        adv(400),
        key("Escape"),
        key("Escape"),
        adv(400),
        check("outer", "exists", false),
        check("dialog", "exists", true),
        cap("dialog-only"),
        click("dialog-close"),
        adv(400),
        check("dialog", "exists", false),
      ],
      { caps },
    );
    const [piNested, piParent, piDialog] = await Promise.all(
      ["nested", "parent", "dialog-only"].map(n => tree(pi.out, n)),
    );
    assert.equal(get(piNested, "outer").name, "Item details");
    assert.equal(get(piNested, "inner").name, "Nested details");
    assert.equal(
      piParent.nodes.some(n => n.state?.focused),
      false,
    );
    assert.equal(
      piDialog.nodes.some(n => n.state?.focused),
      false,
    );
    assert.equal(get(piDialog, "dialog").token, get(piNested, "dialog").token);
  },
);

test(
  "Tooltip & HoverCard delays, instant handoff, 4-side arrow clamping/DPI, hover-over, no focus trap, and initial inside Dialog",
  { timeout: 60000 },
  async () => {
    const caps = [...BASE_CAPS, "surface.scale"];
    const tipOffset = (10 * Math.SQRT2) / 2 + 3;

    // 1. TooltipProvider delays/handoff/warmup-reset + HoverCard delays/hover-over/no-trap
    const hover = await run(
      "hoverMain",
      "hover-main",
      [
        click("program"),
        check("a-button", "focused", true),
        check("a-surface", "exists", false),
        key("Tab"),
        check("b-button", "focused", true),
        check("b-surface", "exists", true),
        key("Tab", ["Shift"]),
        check("a-button", "focused", true),
        adv(100),
        check("a-surface", "role", "tooltip"),
        check("b-surface", "exists", false),
        key("Escape"),
        adv(100),
        check("a-surface", "exists", false),
        check("a-button", "focused", true),
        click("outside"),
        move(150, 218),
        adv(199),
        check("a-surface", "exists", false),
        adv(1),
        check("a-surface", "exists", true),
        adv(100),
        cap("tip-open"),
        move(330, 218),
        check("b-surface", "exists", true),
        adv(1),
        check("a-surface", "exists", false),
        adv(100),
        move(20, 480),
        adv(119),
        check("b-state", "text", "open"),
        adv(1),
        check("b-state", "text", "closed"),
        adv(130),
        check("b-surface", "exists", false),
        move(150, 218),
        adv(300),
        check("a-surface", "exists", true),
        key("Delete"),
        check("a-trigger", "exists", false),
        check("a-surface", "exists", false),
        move(20, 480),
        adv(100),
        move(330, 218),
        adv(199),
        check("b-surface", "exists", false),
        adv(1),
        check("b-surface", "exists", true),
        // HoverCard 700ms open, hover-over persistence, 300ms close, Tab opens & passes through without trapping
        move(20, 480),
        click("card-before"),
        adv(300),
        move(180, 378),
        adv(699),
        check("card", "exists", false),
        adv(1),
        check("card", "exists", true),
        check("card-before", "focused", true),
        adv(200),
        cap("card-open"),
        move(180, 420),
        adv(200),
        check("card", "exists", true),
        key("Escape"),
        adv(1000),
        check("card", "exists", false),
        check("card-before", "focused", true),
        move(180, 378),
        adv(900),
        check("card-value", "text", "Preview 2"),
        move(180, 420),
        adv(200),
        click("card-before"),
        adv(299),
        check("card-state", "text", "open"),
        adv(1),
        check("card-state", "text", "closed"),
        adv(40),
        check("card", "exists", true),
        key("Tab"),
        check("card-trigger", "focused", true),
        check("card-state", "text", "open"),
        check("card-value", "text", "Preview 2"),
        key("Tab"),
        check("card-after", "focused", true),
        check("card-state", "text", "closed"),
        adv(250),
        check("card", "exists", false),
      ],
      { caps },
    );
    const [tipOpen, cardOpen] = await Promise.all(
      ["tip-open", "card-open"].map(n => tree(hover.out, n)),
    );
    const aAnc = get(tipOpen, "a-trigger").boundsLogical,
      aSrf = get(tipOpen, "a-surface").boundsLogical;
    assert.ok(Math.abs(aAnc.y - aSrf.y - aSrf.height - tipOffset) <= 0.65);
    assert.equal(get(tipOpen, "outside").state.focused, true);
    assert.equal(get(cardOpen, "card").role, "dialog");
    assert.ok(
      contains(get(cardOpen, "card").boundsLogical, 180, 420) &&
        contains(get(cardOpen, "card-trigger").boundsLogical, 180, 378),
    );

    // 2. 4-side arrow geometry, clamping, theme & DPI scale 2
    const geo = await run(
      "hoverGeo",
      "hover-geo",
      [
        cap("initial", 0),
        adv(300),
        cap("light"),
        click("theme"),
        adv(300),
        cap("dark"),
        scaleTo(2),
        adv(50),
        cap("dense"),
      ],
      { caps },
    );
    const gf = Object.fromEntries(
      await Promise.all(
        ["initial", "light", "dark", "dense"].map(async n => [n, await tree(geo.out, n)]),
      ),
    );
    assert.equal(
      gf.initial.nodes.some(n => n.state?.focused),
      false,
    );
    const edgeGap = (side, a, s) =>
      side === "top"
        ? a.y - s.y - s.height
        : side === "bottom"
          ? s.y - a.y - a.height
          : side === "left"
            ? a.x - s.x - s.width
            : s.x - a.x - a.width;
    const actualSide = (a, s) =>
      s.y + s.height <= a.y + 0.5
        ? "top"
        : s.y >= a.y + a.height - 0.5
          ? "bottom"
          : s.x + s.width <= a.x + 0.5
            ? "left"
            : "right";
    for (const [hint, expected] of [
      ["flipped", "bottom"],
      ["top", "top"],
      ["left", "left"],
      ["right", "right"],
    ]) {
      const sToks = new Set(),
        aToks = new Set();
      for (const name of ["initial", "light", "dark", "dense"]) {
        const t = gf[name],
          anchor = get(t, `${hint}-anchor`).boundsLogical;
        const surface =
          name === "initial"
            ? parentOf(t, `${hint}-surface`).boundsLogical
            : get(t, `${hint}-surface`).boundsLogical;
        assert.equal(get(t, `${hint}-surface`).role, "tooltip");
        const side = actualSide(anchor, surface);
        assert.equal(side, expected);
        assert.ok(Math.abs(edgeGap(side, anchor, surface) - tipOffset) <= 0.7);
        if (name === "initial") {
          assert.deepEqual(surface, get(gf.light, `${hint}-surface`).boundsLogical);
        } else {
          const arrow = get(t, `${hint}-arrow`).boundsLogical;
          assert.ok(Math.abs(edgeGap(side, anchor, arrow) - 4) <= 1.1);
          const horiz = side === "top" || side === "bottom";
          const edge =
            side === "top"
              ? surface.y + surface.height
              : side === "bottom"
                ? surface.y
                : side === "left"
                  ? surface.x + surface.width
                  : surface.x;
          assert.ok(
            horiz
              ? arrow.y < edge && arrow.y + arrow.height > edge
              : arrow.x < edge && arrow.x + arrow.width > edge,
          );
          const c = horiz
            ? Math.min(
                Math.max(anchor.x + anchor.width / 2, surface.x + 10),
                surface.x + surface.width - 10,
              )
            : Math.min(
                Math.max(anchor.y + anchor.height / 2, surface.y + 10),
                surface.y + surface.height - 10,
              );
          assert.ok(
            Math.abs((horiz ? arrow.x + arrow.width / 2 : arrow.y + arrow.height / 2) - c) <= 1.2,
          );
        }
        sToks.add(get(t, `${hint}-surface`).token);
        aToks.add(get(t, `${hint}-arrow`).token);
      }
      assert.equal(sToks.size, 1);
      assert.equal(aToks.size, 1);
    }
    const fl = get(gf.light, "flipped-surface").boundsLogical,
      an = get(gf.light, "flipped-anchor").boundsLogical;
    assert.ok(
      fl.x >= 7.4 &&
        fl.y >= 7.4 &&
        fl.x + fl.width <= 792.6 &&
        fl.y + fl.height <= 592.6 &&
        Math.abs(fl.x + fl.width / 2 - (an.x + an.width / 2)) > 1,
    );

    // 3. Default-open Tooltip + HoverCard inside Dialog close in order
    await run(
      "hoverInitial",
      "hover-initial",
      [
        adv(300),
        check("tip-button", "focused", true),
        check("tip", "role", "tooltip"),
        check("card", "role", "dialog"),
        key("Escape"),
        adv(200),
        check("card", "exists", false),
        check("tip", "exists", true),
        check("tip-button", "focused", true),
        key("Escape"),
        adv(100),
        check("tip", "exists", false),
        check("dialog", "exists", true),
        key("Tab"),
        check("card-trigger", "focused", true),
        check("card", "exists", true),
        key("Tab"),
        check("close", "focused", true),
        adv(200),
        check("card", "exists", false),
        key("Escape"),
        adv(300),
        check("dialog", "exists", false),
      ],
      { caps },
    );
  },
);

test("inert={!presence.present()} evacuates focus, passes clicks through, settles spring exit, and cancels active drag with reason inert", async () => {
  await run(
    "inertExit",
    "inert-exit",
    [
      check("exiting-panel", "exists", true),
      click("btn-focus-panel"),
      check("panel-btn", "focused", true),
      clickAt(80, 68),
      check("readout-panel", "text", "1"),
      check("readout-lower", "text", "0"),
      click("btn-close"),
      adv(16),
      check("exiting-panel", "exists", true),
      check("panel-btn", "focused", false),
      check("readout-blur", "text", "1"),
      clickAt(80, 68),
      check("readout-lower", "text", "1"),
      check("readout-panel", "text", "1"),
      click("btn-open"),
      adv(16),
      check("exiting-panel", "exists", true),
      clickAt(80, 68),
      check("readout-panel", "text", "2"),
      check("readout-lower", "text", "1"),
      click("btn-close"),
      adv(800),
      check("readout-settled", "text", "true"),
      check("exiting-panel", "exists", false),
      {
        id: id(),
        op: "pointer.down",
        target: { surface: "main", testId: "drag-source" },
        button: "primary",
      },
      { id: id(), op: "pointer.move", target: { surface: "main", testId: "drop-target" } },
      adv(60),
      check("drag-source", "exists", true),
      check("readout-drag", "text", "cancel:inert"),
      {
        id: id(),
        op: "pointer.up",
        target: { surface: "main", testId: "drop-target" },
        button: "primary",
      },
      check("readout-drop", "text", "0"),
    ],
    { width: 400, height: 280, scale: 1, assertEmptyResources: true },
  );
});
