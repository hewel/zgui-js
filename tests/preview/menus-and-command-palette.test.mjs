import assert from "node:assert/strict";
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

const MENU_SOURCE = `
import { Show, createSignal, onCleanup, renderApp, untrack } from "@hewel/zgui";
import type { NativeNode } from "@hewel/zgui";
import {
  Button, DropdownMenu, DropdownMenuContent, DropdownMenuTrigger, MenuCheckboxItem,
  MenuItem, MenuLabel, MenuRadioGroup, MenuRadioItem, MenuSeparator, ThemeProvider,
} from "@hewel/zgui/components";
export const hostApiVersion = 1;
export function mount(root: NativeNode) {
  return renderApp(() => {
    const [dark, setDark] = createSignal(false), [shown, setShown] = createSignal(true);
    const [opened, setOpened] = createSignal(false), [upload, setUpload] = createSignal(false), [shortcuts, setShortcuts] = createSignal(true);
    const [sort, setSort] = createSignal("name"), [radioChanges, setRadioChanges] = createSignal(0);
    const [selections, setSelections] = createSignal(0), [last, setLast] = createSignal("none");
    const bumps = new Map<string, () => void>();
    function Counter(p: { id: string }) {
      const k = untrack(() => p.id);
      const [c, setC] = createSignal(0);
      const bump = () => setC(v => v + 1);
      bumps.set(k, bump);
      onCleanup(() => { if (bumps.get(k) === bump) bumps.delete(k); });
      return <text testId={p.id + "-count"}>{c()}</text>;
    }
    const select = (v: string) => { setLast(v); setSelections(c => c + 1); };
    return (
      <ThemeProvider scheme={dark() ? "dark" : "light"}>
        <box style="position: fixed; inset: 0; background-color: var(--zui-color-background); color: var(--zui-color-foreground)">
          <box style="position: fixed; inset: 0; overflow-y: auto"><box testId="page" style="height: 1400px; flex-shrink: 0" /></box>
          <Show when={shown()}>
            <DropdownMenu onOpenChange={setOpened}>
              <DropdownMenuTrigger testId="trigger" variant="outline" style="position: fixed; left: 32px; top: 24px; width: 180px; height: 36px">Actions</DropdownMenuTrigger>
              <DropdownMenuContent testId="menu" ariaLabel="Actions" style="width: 260px">
                <MenuLabel testId="label">File actions</MenuLabel>
                <MenuItem testId="print" ariaLabel="Print" closeOnSelect={false} shortcut={shortcuts() ? "Ctrl+P" : null} onSelect={() => { select("print"); bumps.get("print")?.(); }}>
                  <text testId="print-body">Print <Counter id="print" /></text>
                </MenuItem>
                <MenuItem testId="disabled" disabled onSelect={() => select("disabled")}>Paused</MenuItem>
                <MenuItem testId="properties" closeOnSelect={false} onSelect={() => select("properties")}>Properties</MenuItem>
                <MenuItem testId="save" onSelect={() => select("save")}>Save</MenuItem>
                <MenuItem testId="send" closeOnSelect={false} onSelect={() => select("send")}><text>{upload() ? "Upload" : "Send now"}</text></MenuItem>
                <MenuSeparator />
                <MenuCheckboxItem testId="upload" checked={upload()} closeOnSelect={false} onCheckedChange={v => { setUpload(v); bumps.get("check")?.(); }}>
                  <text>Use upload action <Counter id="check" /></text>
                </MenuCheckboxItem>
                <MenuCheckboxItem testId="shortcuts" checked={shortcuts()} closeOnSelect={false} onCheckedChange={setShortcuts}>Show shortcuts</MenuCheckboxItem>
                <MenuRadioGroup label="Sort order" value={sort()} onValueChange={v => { setSort(v); setRadioChanges(c => c + 1); }}>
                  <MenuLabel inset>Sort order</MenuLabel>
                  <MenuRadioItem testId="name" value="name" closeOnSelect={false}>Name</MenuRadioItem>
                  <MenuRadioItem testId="date" value="date" closeOnSelect={false}>Date</MenuRadioItem>
                </MenuRadioGroup>
                <MenuSeparator />
                <MenuItem testId="theme" closeOnSelect={false} onSelect={() => setDark(v => !v)}>Toggle theme</MenuItem>
                <MenuItem testId="delete" destructive onSelect={() => select("delete")}>Delete draft</MenuItem>
              </DropdownMenuContent>
            </DropdownMenu>
          </Show>
          <Button testId="toggle-source" variant="outline" style="position: fixed; left: 360px; top: 24px" onClick={() => setShown(v => !v)}>Toggle source</Button>
          <Button testId="outside" variant="outline" style="position: fixed; left: 560px; top: 24px">Outside</Button>
          <column style="position: fixed; left: 360px; top: 90px; width: 400px; gap: 8px; font-size: 14px">
            <text testId="open">{opened() ? "open" : "closed"}</text>
            <text testId="selections">{selections()}</text>
            <text testId="last">{last()}</text>
            <text testId="upload-state">{String(upload())}</text>
            <text testId="shortcut-state">{String(shortcuts())}</text>
            <text testId="sort">{sort()}</text>
            <text testId="radio-changes">{radioChanges()}</text>
          </column>
        </box>
      </ThemeProvider>
    );
  }, root);
}
`;

const MENU_DESCENDANTS_SOURCE = `
import { renderApp } from "@hewel/zgui";
import type { NativeNode } from "@hewel/zgui";
import { DropdownMenu, DropdownMenuContent, DropdownMenuTrigger, MenuItem, MenuLabel, MenuTypeahead, ThemeProvider } from "@hewel/zgui/components";
export const hostApiVersion = 1;
export function mount(root: NativeNode) {
  return renderApp(() => (
    <ThemeProvider scheme="light">
      <box style="position: fixed; inset: 0; background-color: var(--zui-color-background); color: var(--zui-color-foreground)">
        <DropdownMenu>
          <DropdownMenuTrigger testId="trigger" style="position: fixed; left: 32px; top: 24px">Descendant focus</DropdownMenuTrigger>
          <DropdownMenuContent testId="menu" ariaLabel="Descendant actions" style="width: 280px">
            <MenuLabel testId="label">Actions</MenuLabel>
            <MenuItem testId="row-a" closeOnSelect={false}><text>Alpha</text><control testId="child" tabIndex={0}>Inner</control></MenuItem>
            <MenuItem testId="disabled" disabled>Disabled</MenuItem>
            <MenuItem testId="row-b" closeOnSelect={false}>Beta</MenuItem>
            <MenuItem testId="row-c" closeOnSelect={false}>Charlie</MenuItem>
            <control testId="loose" tabIndex={0}>Loose focus</control>
            <MenuTypeahead onKeyDown={e => e.stopPropagation()}><control testId="blocked" tabIndex={0}>Blocked</control></MenuTypeahead>
          </DropdownMenuContent>
        </DropdownMenu>
      </box>
    </ThemeProvider>
  ), root);
}
`;

const SUBMENU_SOURCE = `
import { Show, createSignal, onCleanup, renderApp, untrack } from "@hewel/zgui";
import type { NativeNode } from "@hewel/zgui";
import {
  Button, DropdownMenu, DropdownMenuContent, DropdownMenuTrigger, MenuCheckboxItem,
  MenuItem, MenuLabel, MenuSub, MenuSubContent, MenuSubTrigger, ThemeProvider,
} from "@hewel/zgui/components";
export const hostApiVersion = 1;
export function mount(root: NativeNode) {
  return renderApp(() => {
    const [shown, setShown] = createSignal(true), [dark, setDark] = createSignal(false), [flipped, setFlipped] = createSignal(false);
    const [rootReq, setRootReq] = createSignal(false), [subReq, setSubReq] = createSignal(false);
    const [flag, setFlag] = createSignal(false), [selected, setSelected] = createSignal("none"), [selections, setSelections] = createSignal(0);
    const bumpers: Record<string, () => void> = {};
    function Counter(p: { id: string }) {
      const k = untrack(() => p.id);
      const [c, setC] = createSignal(0);
      bumpers[k] = () => setC(v => v + 1);
      onCleanup(() => { delete bumpers[k]; });
      return <text testId={p.id}>{c()}</text>;
    }
    const select = (v: string) => { setSelected(v); setSelections(c => c + 1); };
    return (
      <ThemeProvider scheme={dark() ? "dark" : "light"}>
        <box style="position: fixed; inset: 0; background-color: var(--zui-color-background); color: var(--zui-color-foreground)">
          <Show when={shown()}>
            <DropdownMenu onOpenChange={setRootReq}>
              <DropdownMenuTrigger testId="root-trigger" style={\`position: fixed; left: \${flipped() ? 580 : 32}px; top: 24px; width: 180px\`}>Files</DropdownMenuTrigger>
              <DropdownMenuContent testId="menu" ariaLabel="Files" style="width: 260px">
                <MenuLabel>Actions</MenuLabel>
                <MenuItem testId="before" closeOnSelect={false}>Before</MenuItem>
                <MenuSub onOpenChange={setSubReq}>
                  <MenuSubTrigger testId="branch"><text>Export</text><Counter id="trigger-count" /></MenuSubTrigger>
                  <MenuSubContent testId="submenu" ariaLabel="Export" style="width: 240px">
                    <MenuItem testId="keep" closeOnSelect={false} onSelect={() => bumpers["sub-count"]?.()}><text>Keep</text><Counter id="sub-count" /></MenuItem>
                    <MenuCheckboxItem testId="flag" checked={flag()} onCheckedChange={setFlag} closeOnSelect={false}>Pin format</MenuCheckboxItem>
                    <MenuSub>
                      <MenuSubTrigger testId="deep-trigger">More</MenuSubTrigger>
                      <MenuSubContent testId="deep" ariaLabel="More formats" style="width: 200px">
                        <MenuItem testId="deep-disabled" disabled>Unavailable</MenuItem>
                        <MenuItem testId="leaf" onSelect={() => select("PDF")}>PDF</MenuItem>
                      </MenuSubContent>
                    </MenuSub>
                    <MenuItem testId="theme" closeOnSelect={false} onSelect={() => setDark(v => !v)}>Toggle theme</MenuItem>
                    <MenuItem testId="csv" onSelect={() => select("CSV")}>CSV</MenuItem>
                  </MenuSubContent>
                </MenuSub>
                <MenuItem testId="after" closeOnSelect={false}>After</MenuItem>
                <MenuSub>
                  <MenuSubTrigger testId="disabled-branch" disabled>Disabled export</MenuSubTrigger>
                  <MenuSubContent testId="disabled-submenu"><MenuItem>Never</MenuItem></MenuSubContent>
                </MenuSub>
              </DropdownMenuContent>
            </DropdownMenu>
          </Show>
          <Button testId="toggle-source" variant="outline" style="position: fixed; left: 240px; top: 24px" onClick={() => setShown(v => !v)}>Toggle source</Button>
          <Button testId="edge" variant="outline" style="position: fixed; left: 400px; top: 24px" onClick={() => setFlipped(v => !v)}>Switch edge</Button>
          <Button testId="outside" variant="outline" style="position: fixed; left: 32px; top: 340px">Outside</Button>
          <row style="position: fixed; left: 32px; top: 410px; gap: 16px; font-size: 14px">
            <text testId="root-state">{rootReq() ? "open" : "closed"}</text>
            <text testId="sub-state">{subReq() ? "open" : "closed"}</text>
            <text testId="pinned">{flag() ? "true" : "false"}</text>
            <text testId="selected">{selected()}</text>
            <text testId="selections">{selections()}</text>
          </row>
        </box>
      </ThemeProvider>
    );
  }, root);
}
`;

const CONTROLLED_STACK_SOURCE = `
import { createSignal, renderApp } from "@hewel/zgui";
import type { NativeNode } from "@hewel/zgui";
import {
  Button, DropdownMenu, DropdownMenuContent, DropdownMenuTrigger, MenuCheckboxItem,
  MenuItem, MenuRadioGroup, MenuRadioItem, MenuSub, MenuSubContent, MenuSubTrigger, ThemeProvider,
} from "@hewel/zgui/components";
export const hostApiVersion = 1;
export function mount(root: NativeNode) {
  return renderApp(() => {
    const [rootOpen, setRootOpen] = createSignal(false), [subOpen, setSubOpen] = createSignal(false);
    const [rootReqs, setRootReqs] = createSignal(0), [subReqs, setSubReqs] = createSignal(0), [subLast, setSubLast] = createSignal("none");
    const [checks, setChecks] = createSignal(0), [radios, setRadios] = createSignal(0);
    return (
      <ThemeProvider scheme="light">
        <box style="position: fixed; inset: 0; background-color: var(--zui-color-background); color: var(--zui-color-foreground)">
          <DropdownMenu open={rootOpen()} onOpenChange={() => setRootReqs(v => v + 1)}>
            <DropdownMenuTrigger testId="trigger" style="position: fixed; left: 32px; top: 24px; width: 180px; height: 36px">Controlled</DropdownMenuTrigger>
            <DropdownMenuContent testId="menu" ariaLabel="Controlled actions" style="width: 240px">
              <MenuCheckboxItem testId="flag" checked={true} onCheckedChange={() => setChecks(v => v + 1)}>Flag</MenuCheckboxItem>
              <MenuRadioGroup value="a" onValueChange={() => setRadios(v => v + 1)}>
                <MenuRadioItem testId="radio-a" value="a">Alpha</MenuRadioItem>
                <MenuRadioItem testId="radio-b" value="b">Beta</MenuRadioItem>
              </MenuRadioGroup>
              <MenuSub open={subOpen()} onOpenChange={v => { setSubReqs(n => n + 1); setSubLast(v ? "open" : "closed"); }}>
                <MenuSubTrigger testId="branch">Controlled export</MenuSubTrigger>
                <MenuSubContent testId="submenu" style="width: 200px">
                  <MenuItem testId="keep" closeOnSelect={false}>Keep</MenuItem>
                </MenuSubContent>
              </MenuSub>
            </DropdownMenuContent>
          </DropdownMenu>
          <Button testId="accept-root" style="position: fixed; left: 500px; top: 24px" onClick={() => setRootOpen(v => !v)}>Accept root</Button>
          <Button testId="accept-sub" style="position: fixed; left: 610px; top: 24px" onClick={() => setSubOpen(v => !v)}>Accept sub</Button>
          <Button testId="outside" variant="outline" style="position: fixed; left: 710px; top: 24px">Outside</Button>
          <column style="position: fixed; left: 500px; top: 90px; gap: 8px">
            <text testId="root-open">{rootOpen() ? "open" : "closed"}</text>
            <text testId="root-requests">{rootReqs()}</text>
            <text testId="checks">{checks()}</text>
            <text testId="radios">{radios()}</text>
            <text testId="sub-open">{subOpen() ? "open" : "closed"}</text>
            <text testId="sub-requests">{subReqs()}</text>
            <text testId="sub-last">{subLast()}</text>
          </column>
        </box>
      </ThemeProvider>
    );
  }, root);
}
`;

const INITIAL_STACK_SOURCE = `
import { createSignal, focus, renderApp } from "@hewel/zgui";
import type { NativeNode } from "@hewel/zgui";
import {
  Button, Dialog, DialogContent, DialogTitle, DialogTrigger, DropdownMenu,
  DropdownMenuContent, DropdownMenuTrigger, MenuItem, MenuSub, MenuSubContent, MenuSubTrigger, ThemeProvider,
} from "@hewel/zgui/components";
export const hostApiVersion = 1;
export function mount(root: NativeNode) {
  return renderApp(() => {
    let trigger!: NativeNode;
    let initialSub = true;
    const [count, setCount] = createSignal(0);
    return (
      <ThemeProvider scheme="dark">
        <box style="position: fixed; inset: 0; background-color: var(--zui-color-background); color: var(--zui-color-foreground)">
          <Dialog defaultOpen>
            <DialogTrigger testId="dialog-trigger">Open dialog</DialogTrigger>
            <DialogContent testId="dialog" dismissControl={false} style="width: 480px">
              <DialogTitle>Initial menu stack</DialogTitle>
              <Button testId="prepare" onClick={() => focus(trigger)}>Focus trigger</Button>
              <DropdownMenu defaultOpen onOpenChange={open => { if (!open) initialSub = false; }}>
                <DropdownMenuTrigger testId="root-trigger" ref={n => { trigger = n; }}>Files</DropdownMenuTrigger>
                <DropdownMenuContent testId="menu" style="width: 180px">
                  <MenuItem testId="keep" closeOnSelect={false} onSelect={() => setCount(n => n + 1)}>Keep open</MenuItem>
                  <MenuSub defaultOpen={initialSub}>
                    <MenuSubTrigger testId="branch">Export</MenuSubTrigger>
                    <MenuSubContent testId="submenu" style="width: 180px">
                      <MenuSub defaultOpen={initialSub}>
                        <MenuSubTrigger testId="deep-trigger">More</MenuSubTrigger>
                        <MenuSubContent testId="deep" style="width: 180px">
                          <MenuItem testId="leaf" closeOnSelect={false}>PDF</MenuItem>
                        </MenuSubContent>
                      </MenuSub>
                    </MenuSubContent>
                  </MenuSub>
                </DropdownMenuContent>
              </DropdownMenu>
              <text testId="count">{count()}</text>
            </DialogContent>
          </Dialog>
        </box>
      </ThemeProvider>
    );
  }, root);
}
`;

const PRIMITIVES_CSS = `
.surface { width: 100%; height: 100%; background-color: #161b22; color: #f0f6fc; border-radius: 10px; padding: 6px; }
.panel { position: fixed; width: 180px; background-color: #161b22; color: #f0f6fc; border: 1px solid #30363d; border-radius: 8px; padding: 6px; display: flex; flex-direction: column; gap: 2px; }
.list { display: flex; flex-direction: column; gap: 2px; }
.item { display: flex; flex-direction: row; align-items: center; justify-content: space-between; height: 28px; padding: 0 10px; border-radius: 6px; color: #f0f6fc; background-color: transparent; }
.item[data-highlighted="true"], .item[data-state="open"] { background-color: #1f6feb; color: #ffffff; }
.item[data-disabled="true"] { opacity: 0.45; }
.btn { height: 28px; padding: 0 10px; border-radius: 6px; background-color: #21262d; color: #f0f6fc; }
`;

const PRIMITIVES_PORTAL_SOURCE = `
import { Portal, Show, createSignal, renderApp, type NativeNode } from "@hewel/zgui";
import { MenuItemPrimitive, MenuListPrimitive, MenuRootPrimitive, MenuSubContentPrimitive, MenuSubPrimitive, MenuSubTriggerPrimitive } from "@hewel/zgui/primitives";
import styles from "./menu.module.css";
export const hostApiVersion = 1;
export function mount(root: NativeNode): () => void {
  return renderApp(() => {
    const [rootOpen, setRootOpen] = createSignal(true), [l1Open, setL1Open] = createSignal(false);
    const [l2Open, setL2Open] = createSignal(false), [l3Open, setL3Open] = createSignal(false), [vetoL3, setVetoL3] = createSignal(false);
    return (
      <column style={{ width: "100%", height: "100%", padding: "12px", gap: "8px", "background-color": "#0d1117", color: "#f0f6fc" }}>
        <row style={{ gap: "8px" }}>
          <control testId="toggle-veto" class={styles.btn} tabIndex={0} onClick={() => setVetoL3(v => !v)}><text>{vetoL3() ? "Veto: ON" : "Veto: OFF"}</text></control>
          <control testId="reopen-root" class={styles.btn} tabIndex={0} onClick={() => setRootOpen(true)}><text>Reopen</text></control>
        </row>
        <text testId="state-stack">{[rootOpen(), l1Open(), l2Open(), l3Open()].map(Number).join(",")}</text>
        <MenuRootPrimitive open={rootOpen()} onOpenChange={setRootOpen}>
          <Show when={rootOpen()}>
            <Portal layer="popover">
              <MenuListPrimitive testId="l0-list" class={styles.panel} style={{ left: "24px", top: "96px" }} dismissLayer="popover" label="Root">
                <MenuItemPrimitive testId="l0-before" class={styles.item} closeOnSelect={false}><text>Before</text></MenuItemPrimitive>
                <MenuSubPrimitive open={l1Open()} onOpenChange={setL1Open}>
                  <MenuSubTriggerPrimitive testId="l1-trigger" class={styles.item}><text>Level 1</text></MenuSubTriggerPrimitive>
                  <Show when={l1Open()}>
                    <Portal layer="popover">
                      <MenuSubContentPrimitive testId="l1-content" class={styles.panel} style={{ left: "212px", top: "96px" }} dismissLayer="popover" label="Level 1">
                        <MenuItemPrimitive testId="l1-item" class={styles.item} closeOnSelect={false}><text>L1</text></MenuItemPrimitive>
                        <MenuSubPrimitive open={l2Open()} onOpenChange={setL2Open}>
                          <MenuSubTriggerPrimitive testId="l2-trigger" class={styles.item}><text>Level 2</text></MenuSubTriggerPrimitive>
                          <Show when={l2Open()}>
                            <Portal layer="popover">
                              <MenuSubContentPrimitive testId="l2-content" class={styles.panel} style={{ left: "400px", top: "96px" }} dismissLayer="popover" label="Level 2">
                                <MenuItemPrimitive testId="l2-item" class={styles.item} closeOnSelect={false}><text>L2</text></MenuItemPrimitive>
                                <MenuSubPrimitive open={l3Open()} onOpenChange={next => { if (!next && vetoL3()) return; setL3Open(next); }}>
                                  <MenuSubTriggerPrimitive testId="l3-trigger" class={styles.item}><text>Level 3</text></MenuSubTriggerPrimitive>
                                  <Show when={l3Open()}>
                                    <Portal layer="popover">
                                      <MenuSubContentPrimitive testId="l3-content" class={styles.panel} style={{ left: "588px", top: "96px" }} dismissLayer="popover" label="Level 3">
                                        <MenuItemPrimitive testId="l3-leaf" class={styles.item} closeOnSelect={false}><text>L3 Leaf</text></MenuItemPrimitive>
                                        <MenuItemPrimitive testId="l3-release-veto" class={styles.item} closeOnSelect={false} onSelect={() => setVetoL3(false)}><text>Release Veto</text></MenuItemPrimitive>
                                      </MenuSubContentPrimitive>
                                    </Portal>
                                  </Show>
                                </MenuSubPrimitive>
                              </MenuSubContentPrimitive>
                            </Portal>
                          </Show>
                        </MenuSubPrimitive>
                      </MenuSubContentPrimitive>
                    </Portal>
                  </Show>
                </MenuSubPrimitive>
              </MenuListPrimitive>
            </Portal>
          </Show>
        </MenuRootPrimitive>
      </column>
    );
  }, root);
}
`;

const PRIMITIVES_POPUP_SOURCE = `
import { LayerSurface, PopupSurface, Show, createSignal, renderApp, type NativeNode } from "@hewel/zgui";
import {
  MenuCheckboxItemPrimitive, MenuItemPrimitive, MenuListPrimitive, MenuRadioGroupPrimitive,
  MenuRadioItemPrimitive, MenuRootPrimitive, MenuSubContentPrimitive, MenuSubPrimitive, MenuSubTriggerPrimitive,
} from "@hewel/zgui/primitives";
import styles from "./menu.module.css";
export const hostApiVersion = 1;
export function mount(root: NativeNode): () => void {
  return renderApp(() => {
    const [parentOpen, setParentOpen] = createSignal(true), [subAOpen, setSubAOpen] = createSignal(false), [subBOpen, setSubBOpen] = createSignal(false);
    const [lastAction, setLastAction] = createSignal("none"), [muted, setMuted] = createSignal(false), [profile, setProfile] = createSignal("balanced");
    const [parentDismiss, setParentDismiss] = createSignal(0), [subADismiss, setSubADismiss] = createSignal(0), [lateFocus, setLateFocus] = createSignal(0);
    return (
      <column style={{ width: "100%", height: "100%", padding: "12px", gap: "6px", "background-color": "#0d1117", color: "#f0f6fc" }}>
        <text testId="status-open">{[parentOpen(), subAOpen(), subBOpen()].map(Number).join(",")}</text>
        <text testId="status-action">{lastAction()}</text>
        <text testId="status-muted">{String(muted())}</text>
        <text testId="status-profile">{profile()}</text>
        <text testId="status-dismiss">{parentDismiss() + "," + subADismiss()}</text>
        <text testId="status-late-focus">{String(lateFocus())}</text>
        <control testId="reopen-parent" class={styles.btn} tabIndex={0} onClick={() => { setSubAOpen(false); setSubBOpen(false); setParentOpen(true); }}><text>Reopen</text></control>
        <LayerSurface name="bar" anchor={["top"]} width={480} height={32}><text testId="bar-label">Wayland Bar</text></LayerSurface>
        <MenuRootPrimitive open={parentOpen()} onOpenChange={setParentOpen}>
          <Show when={parentOpen()}>
            <PopupSurface name="parent-menu" parent="bar" anchorRect={{ x: 16, y: 0, width: 32, height: 32 }} width={220} height={260}
              placement={{ anchor: "bottom-left", gravity: "bottom-right", flip: true, slide: true }} grab
              onDismiss={() => { setParentDismiss(n => n + 1); setParentOpen(false); }}>
              <scroll class={styles.surface}>
                <MenuListPrimitive testId="parent-list" class={styles.list} label="Tray menu">
                  <MenuItemPrimitive testId="item-refresh" class={styles.item} closeOnSelect={false} onSelect={() => setLastAction("refresh")}><text>Refresh</text></MenuItemPrimitive>
                  <MenuItemPrimitive testId="item-disabled" class={styles.item} disabled onSelect={() => setLastAction("bad")}><text>Disabled</text></MenuItemPrimitive>
                  <MenuCheckboxItemPrimitive testId="item-mute" class={styles.item} checked={muted()} onCheckedChange={setMuted} closeOnSelect={false}>
                    <text>{muted() ? "Muted [x]" : "Muted [ ]"}</text>
                  </MenuCheckboxItemPrimitive>
                  <MenuRadioGroupPrimitive value={profile()} onValueChange={setProfile} label="Power">
                    <MenuRadioItemPrimitive testId="radio-balanced" class={styles.item} value="balanced" closeOnSelect={false}><text>Balanced</text></MenuRadioItemPrimitive>
                    <MenuRadioItemPrimitive testId="radio-perf" class={styles.item} value="performance" closeOnSelect={false}><text>Performance</text></MenuRadioItemPrimitive>
                  </MenuRadioGroupPrimitive>
                  <MenuSubPrimitive open={subAOpen()} onOpenChange={setSubAOpen}>
                    <MenuSubTriggerPrimitive testId="sub-a-trigger" class={styles.item} onFocus={() => { if (!parentOpen()) setLateFocus(n => n + 1); }}><text>Sub A</text></MenuSubTriggerPrimitive>
                    <Show when={subAOpen()}>
                      <PopupSurface name="child-sub-a" parent="parent-menu" anchorRect={{ x: 0, y: 150, width: 220, height: 28 }} width={180} height={90}
                        placement={{ anchor: "right", gravity: "right", flip: true, slide: true }}
                        onDismiss={() => { setSubADismiss(n => n + 1); setSubAOpen(false); }}>
                        <box class={styles.surface}><MenuSubContentPrimitive testId="sub-a-content" class={styles.list} label="Sub A"><MenuItemPrimitive testId="sub-a-item" class={styles.item} closeOnSelect={false}><text>Sub A Item</text></MenuItemPrimitive></MenuSubContentPrimitive></box>
                      </PopupSurface>
                    </Show>
                  </MenuSubPrimitive>
                  <MenuSubPrimitive open={subBOpen()} onOpenChange={setSubBOpen}>
                    <MenuSubTriggerPrimitive testId="sub-b-trigger" class={styles.item}><text>Sub B</text></MenuSubTriggerPrimitive>
                    <Show when={subBOpen()}>
                      <PopupSurface name="child-sub-b" parent="parent-menu" anchorRect={{ x: 0, y: 180, width: 220, height: 28 }} width={180} height={90}
                        placement={{ anchor: "right", gravity: "right", flip: true, slide: true }} onDismiss={() => setSubBOpen(false)}>
                        <box class={styles.surface}><MenuSubContentPrimitive testId="sub-b-content" class={styles.list} label="Sub B"><MenuItemPrimitive testId="sub-b-item" class={styles.item} closeOnSelect={false}><text>Sub B Item</text></MenuItemPrimitive></MenuSubContentPrimitive></box>
                      </PopupSurface>
                    </Show>
                  </MenuSubPrimitive>
                </MenuListPrimitive>
              </scroll>
            </PopupSurface>
          </Show>
        </MenuRootPrimitive>
      </column>
    );
  }, root);
}
`;

const CONTEXT_MENU_SOURCE = `
import { createSignal, renderApp } from "@hewel/zgui";
import type { NativeNode } from "@hewel/zgui";
import {
  Button, ContextMenu, ContextMenuContent, ContextMenuTrigger, MenuCheckboxItem, MenuItem,
  MenuLabel, MenuRadioGroup, MenuRadioItem, MenuSeparator, MenuSub, MenuSubContent, MenuSubTrigger, ThemeProvider, useContextMenuPlace,
} from "@hewel/zgui/components";
export const hostApiVersion = 1;
export function mount(root: NativeNode) {
  return renderApp(() => {
    const [open, setOpen] = createSignal(false), [grid, setGrid] = createSignal(false), [zoom, setZoom] = createSignal("100");
    const [last, setLast] = createSignal("none"), [btnClicks, setBtnClicks] = createSignal(0), [req, setReq] = createSignal("none");
    function PlaceTrigger() {
      const place = useContextMenuPlace();
      return <Button testId="place-btn" variant="outline" style="position: fixed; left: 560px; top: 18px" onClick={() => place?.openAt({ x: 320, y: 240 })}>Open at</Button>;
    }
    return (
      <ThemeProvider scheme="light">
        <box style="position: fixed; inset: 0; background-color: var(--zui-color-background); color: var(--zui-color-foreground)">
          <row style="position: fixed; left: 80px; top: 18px; gap: 16px; align-items: center; font-size: 14px">
            <text testId="open-state">{open() ? "open" : "closed"}</text>
            <text testId="last-action">{last()}</text>
            <text testId="btn-clicks">{btnClicks()}</text>
            <text testId="menu-req">{req()}</text>
          </row>
          <ContextMenu onOpenChange={setOpen}>
            <PlaceTrigger />
            <ContextMenuTrigger testId="area"
              onContextMenu={e => setReq(\`\${Math.round(e.position.x)},\${Math.round(e.position.y)}:\${e.pointerKind}\`)}
              style="position: fixed; left: 80px; top: 72px; width: 690px; height: 495px; padding: 20px; border: 1px solid var(--zui-color-border); background-color: var(--zui-color-card)">
              <Button testId="canvas-btn" variant="secondary" style="position: absolute; left: 20px; top: 80px; width: 140px; height: 36px" onClick={() => setBtnClicks(n => n + 1)}>Canvas Button</Button>
            </ContextMenuTrigger>
            <ContextMenuContent testId="menu" ariaLabel="Canvas actions" style="width: 220px">
              <MenuLabel>Canvas</MenuLabel>
              <MenuItem testId="copy" shortcut="Ctrl+C" onSelect={() => setLast("copy")}>Copy</MenuItem>
              <MenuSeparator />
              <MenuCheckboxItem testId="grid" checked={grid()} closeOnSelect={false} onCheckedChange={v => { setGrid(v); setLast(v ? "grid-on" : "grid-off"); }}>Show grid</MenuCheckboxItem>
              <MenuRadioGroup label="Zoom" value={zoom()} onValueChange={v => { setZoom(v); setLast(\`zoom-\${v}\`); }}>
                <MenuRadioItem testId="zoom-100" value="100">100%</MenuRadioItem>
                <MenuRadioItem testId="zoom-200" value="200">200%</MenuRadioItem>
              </MenuRadioGroup>
              <MenuSub>
                <MenuSubTrigger testId="export-sub">Export as</MenuSubTrigger>
                <MenuSubContent testId="export-menu" style="width: 180px">
                  <MenuItem testId="export-png" onSelect={() => setLast("export-png")}>PNG image</MenuItem>
                </MenuSubContent>
              </MenuSub>
            </ContextMenuContent>
          </ContextMenu>
        </box>
      </ThemeProvider>
    );
  }, root);
}
`;

const MENUBAR_SOURCE = `
import { createSignal, renderApp } from "@hewel/zgui";
import type { NativeNode } from "@hewel/zgui";
import {
  Button, Menubar, MenubarCheckboxItem, MenubarContent, MenubarGroup, MenubarItem, MenubarLabel,
  MenubarMenu, MenubarRadioGroup, MenubarRadioItem, MenubarSeparator, MenubarTrigger,
  MenuItem, MenuSub, MenuSubContent, MenuSubTrigger, ThemeProvider,
} from "@hewel/zgui/components";
export const hostApiVersion = 1;
export function mount(root: NativeNode) {
  return renderApp(() => {
    const [wrap, setWrap] = createSignal(false), [layout, setLayout] = createSignal("single");
    const [last, setLast] = createSignal("none"), [outsideClicks, setOutsideClicks] = createSignal(0);
    return (
      <ThemeProvider scheme="light">
        <box style="position: fixed; inset: 0; background-color: var(--zui-color-background); color: var(--zui-color-foreground)">
          <row style="position: fixed; left: 24px; top: 20px; gap: 16px; align-items: center">
            <Menubar testId="bar" label="Workspace menu">
              <MenubarMenu value="file">
                <MenubarTrigger testId="file-trigger">File</MenubarTrigger>
                <MenubarContent testId="file-content">
                  <MenubarItem testId="file-disabled" disabled>Disabled</MenubarItem>
                  <MenubarItem testId="file-new" shortcut="Ctrl+N" onSelect={() => setLast("new")}>New file</MenubarItem>
                  <MenubarItem testId="file-open" shortcut="Ctrl+O" closeOnSelect={false} onSelect={() => setLast("open")}>Open recent</MenubarItem>
                  <MenubarSeparator />
                  <MenuSub>
                    <MenuSubTrigger testId="file-export">Export</MenuSubTrigger>
                    <MenuSubContent testId="file-export-sub" style="width: 170px"><MenuItem testId="export-pdf" onSelect={() => setLast("export-pdf")}>PDF</MenuItem></MenuSubContent>
                  </MenuSub>
                </MenubarContent>
              </MenubarMenu>
              <MenubarMenu value="edit">
                <MenubarTrigger testId="edit-trigger">Edit</MenubarTrigger>
                <MenubarContent testId="edit-content">
                  <MenubarLabel>History</MenubarLabel>
                  <MenubarGroup label="Edit actions">
                    <MenubarItem testId="edit-undo" onSelect={() => setLast("undo")}>Undo</MenubarItem>
                    <MenubarItem testId="edit-redo" onSelect={() => setLast("redo")}>Redo</MenubarItem>
                  </MenubarGroup>
                </MenubarContent>
              </MenubarMenu>
              <MenubarMenu value="tools">
                <MenubarTrigger testId="tools-trigger" disabled>Tools</MenubarTrigger>
                <MenubarContent testId="tools-content"><MenubarItem>Inspect</MenubarItem></MenubarContent>
              </MenubarMenu>
              <MenubarMenu value="view">
                <MenubarTrigger testId="view-trigger">View</MenubarTrigger>
                <MenubarContent testId="view-content">
                  <MenubarCheckboxItem testId="view-wrap" checked={wrap()} onCheckedChange={v => { setWrap(v); setLast(v ? "wrap-on" : "wrap-off"); }}>Word wrap</MenubarCheckboxItem>
                  <MenubarSeparator />
                  <MenubarRadioGroup label="Layout" value={layout()} onValueChange={v => { setLayout(v); setLast(\`layout-\${v}\`); }}>
                    <MenubarRadioItem testId="layout-single" value="single">Single pane</MenubarRadioItem>
                    <MenubarRadioItem testId="layout-split" value="split">Split view</MenubarRadioItem>
                  </MenubarRadioGroup>
                </MenubarContent>
              </MenubarMenu>
            </Menubar>
            <Button testId="outside" variant="outline" onClick={() => { setOutsideClicks(n => n + 1); setLast("outside"); }}>Outside</Button>
          </row>
          <column style="position: fixed; left: 420px; top: 96px; gap: 8px; font-size: 14px">
            <text testId="wrap-state">{String(wrap())}</text>
            <text testId="layout-state">{layout()}</text>
            <text testId="last-action">{last()}</text>
            <text testId="outside-clicks">{outsideClicks()}</text>
          </column>
        </box>
      </ThemeProvider>
    );
  }, root);
}
`;

const COMMAND_PALETTE_SOURCE = `
import { createEffect, createSignal, renderApp } from "@hewel/zgui";
import type { NativeNode } from "@hewel/zgui";
import { Button, CommandPalette, CommandPaletteProvider, ThemeProvider, useCommandPalette } from "@hewel/zgui/components";
import type { CommandItem } from "@hewel/zgui/components";
export const hostApiVersion = 1;
function buildCommands(record: (id: string) => void): readonly CommandItem[] {
  const base: CommandItem[] = [
    { id: "cmd-00", label: "Alpha Workspace Overview", group: "Navigation", shortcut: ["Ctrl", "P"], keywords: ["jump", "overview"], onSelect: () => record("cmd-00") },
    { id: "cmd-01", label: "Disabled Maintenance Action", group: "Navigation", disabled: true, onSelect: () => record("cmd-01") },
    { id: "cmd-02", label: "Open Workspace Settings", group: "Navigation", description: "Configure preferences", shortcut: "Ctrl+,", keywords: ["config", "prefs"], onSelect: () => record("cmd-02") },
    { id: "cmd-03", label: "Toggle Split Editor", group: "Editor", shortcut: ["Ctrl", "\\\\"], onSelect: () => record("cmd-03") },
  ];
  const groups = ["Editor", "Workspace", "Tools"];
  for (let i = 4; i < 40; i++) {
    const k = \`cmd-\${String(i).padStart(2, "0")}\`;
    base.push({ id: k, label: \`Command Action \${String(i).padStart(2, "0")}\`, group: groups[i % groups.length], disabled: i === 38, onSelect: () => record(k) });
  }
  return base;
}
function ScopeA(p: { record: (id: string) => void; setActive: (id: string | null) => void }) {
  const pal = useCommandPalette();
  createEffect(() => true, () => pal.registerCommand({ id: "cmd-dyn-a", label: "Dynamic Scope A Probe", group: "Tools", shortcut: "F9", onSelect: () => p.record("cmd-dyn-a") }));
  return (
    <row style={{ gap: "8px" }}>
      <Button testId="cp-trigger-a" onClick={() => pal.setOpen(true)}>Open A</Button>
      <CommandPalette testId="cp-dialog-a" inputTestId="cp-input-a" listTestId="cp-list-a" emptyTestId="cp-empty-a" emptyText="No commands match" onActiveIdChange={p.setActive} />
    </row>
  );
}
function ScopeB(p: { record: (id: string) => void; setActive: (id: string | null) => void }) {
  const pal = useCommandPalette();
  createEffect(() => true, () => pal.registerCommands([{ id: "scope-b-only", label: "Scope B Isolated Command", group: "Secondary", onSelect: () => p.record("scope-b-only") }]));
  return (
    <row style={{ gap: "8px" }}>
      <Button testId="cp-trigger-b" onClick={() => pal.setOpen(true)}>Open B</Button>
      <CommandPalette testId="cp-dialog-b" inputTestId="cp-input-b" listTestId="cp-list-b" emptyTestId="cp-empty-b" emptyText="Scope B empty" onActiveIdChange={p.setActive} />
    </row>
  );
}
export function mount(root: NativeNode): () => void {
  return renderApp(() => {
    const [log, setLog] = createSignal("executions:0:none"), [active, setActive] = createSignal("none");
    let count = 0;
    const record = (k: string) => { count += 1; setLog(\`executions:\${count}:\${k}\`); };
    const onActive = (k: string | null) => setActive(k ?? "none");
    return (
      <ThemeProvider>
        <column style={{ width: "100%", height: "100%", padding: "20px", gap: "12px" }}>
          <label testId="cp-log">{log()}</label>
          <label testId="cp-active-id">{active()}</label>
          <CommandPaletteProvider commands={buildCommands(record)}><ScopeA record={record} setActive={onActive} /></CommandPaletteProvider>
          <CommandPaletteProvider><ScopeB record={record} setActive={onActive} /></CommandPaletteProvider>
        </column>
      </ThemeProvider>
    );
  }, root);
}
`;

const VF_GRID_SOURCE = `
import { VirtualGrid, createSignal, focus, renderApp } from "@hewel/zgui";
import type { NativeNode, VirtualListController } from "@hewel/zgui";
import { createVirtualFocus } from "@hewel/zgui/primitives";
export const hostApiVersion = 1;
const TILES = Array.from({ length: 32 }, (_, i) => ({ id: \`tile-\${String(i).padStart(2, "0")}\`, label: \`Tile \${String(i).padStart(2, "0")}\`, disabled: i === 1 }));
export function mount(root: NativeNode): () => void {
  return renderApp(() => {
    const [query, setQuery] = createSignal(""), [activated, setActivated] = createSignal("none");
    let gridCtrl: VirtualListController | null = null;
    const vf = createVirtualFocus({
      items: () => TILES, getId: t => t.id, isDisabled: t => t.disabled, columns: 6, textValue: query,
      onReveal(_id, idx) { gridCtrl?.scrollToIndex(idx, { align: "auto", behavior: "instant" }); },
      onActivate(tile) { setActivated(tile.id); },
    });
    return (
      <column style={{ width: "100%", height: "100%", padding: "12px", gap: "8px" }}>
        <row style={{ gap: "12px" }}>
          <text testId="vf-active-id">{vf.activeId() ?? "none"}</text>
          <text testId="vf-node-mounted">{vf.activeNode() !== null ? "mounted" : "null"}</text>
          <text testId="vf-activated">{activated()}</text>
        </row>
        <field testId="vf-search" role="comboBox" ariaActiveDescendant={vf.activeNode()} value={query()}
          onInput={e => setQuery(e.value)} onKeyDown={vf.onKeyDown} style={{ width: "280px", height: "32px" }} ref={el => { focus(el); }} />
        <VirtualGrid testId="vf-grid" each={TILES} keyed={t => t.id} columns={6} itemHeight={48} initialHeight={100} overscan={1}
          controller={c => { gridCtrl = c; }} style={{ height: "100px", width: "420px" }}>
          {acc => {
            const k = acc().id;
            return <control role="listBoxOption" tabIndex={-1} ref={el => { vf.register(k, el); }} selected={vf.activeId() === k} disabled={acc().disabled} style={{ height: "44px", width: "64px" }}><text>{acc().label}</text></control>;
          }}
        </VirtualGrid>
      </column>
    );
  }, root);
}
`;

let temp;
const bundles = {};
before(async () => {
  temp = await createTempWorkspace("preview-menus-palette-");
  const specs = [
    ["menu", MENU_SOURCE],
    ["menuDesc", MENU_DESCENDANTS_SOURCE],
    ["submenu", SUBMENU_SOURCE],
    ["controlled", CONTROLLED_STACK_SOURCE],
    ["initial", INITIAL_STACK_SOURCE],
    ["primPortal", PRIMITIVES_PORTAL_SOURCE, { files: { "src/menu.module.css": PRIMITIVES_CSS } }],
    [
      "primPopup",
      PRIMITIVES_POPUP_SOURCE,
      { capabilities: { shellSurfaces: true }, files: { "src/menu.module.css": PRIMITIVES_CSS } },
    ],
    ["contextMenu", CONTEXT_MENU_SOURCE],
    ["menubar", MENUBAR_SOURCE],
    ["palette", COMMAND_PALETTE_SOURCE],
    ["vfGrid", VF_GRID_SOURCE],
  ];
  for (const [k, src, extra = {}] of specs) {
    const slug = k.replace(/[A-Z]/g, c => `-${c.toLowerCase()}`);
    bundles[k] = await buildFixtureApp(path.join(temp.dir, `app-${slug}`), `mp-${slug}`, src, {
      rawSource: true,
      ...extra,
    });
  }
});
after(async () => {
  await temp?.cleanup();
});

let serial = 0;
const id = () => `step-${++serial}`;
const click = (testId, surface = "main", button = "primary") => ({
  id: id(),
  op: "pointer.click",
  target: { surface, testId },
  button,
});
const clickAt = (x, y, button = "primary") => ({
  id: id(),
  op: "pointer.click",
  surface: "main",
  position: { x, y },
  button,
});
const moveTo = (testId, surface = "main") => ({
  id: id(),
  op: "pointer.move",
  target: { surface, testId },
});
const move = (x, y) => ({ id: id(), op: "pointer.move", surface: "main", position: { x, y } });
const ptr = (op, where, button = "primary") => ({
  id: id(),
  op,
  button,
  ...(typeof where === "string"
    ? { target: { surface: "main", testId: where } }
    : { surface: "main", position: where }),
});
const touch = (op, x, y) => ({
  id: id(),
  op,
  surface: "main",
  position: { x, y },
  button: "primary",
  pointer: { id: "1", kind: "touch", primary: true },
});
const key = (name, modifiers, surface = "main") => ({
  id: id(),
  op: "key.press",
  surface,
  key: name,
  ...(modifiers ? { modifiers } : {}),
});
const char = (ch, modifiers) => key({ character: ch }, modifiers);
const commitText = value => ({ id: id(), op: "text.commit", surface: "main", text: value });
const check = (testId, property, equals, surface = "main") => ({
  id: id(),
  op: "assert",
  target: { surface, testId },
  check: { property, equals },
});
const cap = (captureId, extra = {}) => ({ id: id(), op: "capture", captureId, ...extra });
const adv = byMs => ({ id: id(), op: "clock.advance", byMs });
const scaleTo = scale => ({ id: id(), op: "surface.scale", surface: "main", scale });
const resize = (width, height) => ({
  id: id(),
  op: "surface.resize",
  surface: "main",
  width,
  height,
});
const wheelBg = delta => ({
  id: id(),
  op: "wheel",
  surface: "main",
  position: { x: 760, y: 580 },
  delta: { x: 0, y: delta, unit: "pixels" },
});

const MENU_CAPS = [
  "pixels",
  "virtual-time",
  "selectors.test-id",
  "selectors.semantic",
  "input.pointer",
  "input.keyboard",
  "input.wheel",
  "tree.inspect",
  "surface.scale",
];
const run = (variant, name, steps, opts = {}) =>
  runScenario({
    projectDir: temp.dir,
    bundle: bundles[variant],
    profile: functionalProfile,
    name,
    id: `mp-${name}`,
    requiredCapabilities: MENU_CAPS,
    steps,
    timeoutMs: 30_000,
    ...opts,
  });

const posOf = (t, testId) => {
  const p = t.nodes.find(n => n.token === get(t, testId).parent);
  assert.ok(p?.boundsLogical, `missing positioner for ${testId}`);
  return p.boundsLogical;
};
const descendants = (t, testId) => {
  const kids = new Map();
  for (const n of t.nodes) {
    if (!n.parent) continue;
    (kids.get(n.parent) ?? kids.set(n.parent, []).get(n.parent)).push(n);
  }
  const out = [];
  const walk = tok => {
    for (const c of kids.get(tok) ?? []) {
      out.push(c);
      walk(c.token);
    }
  };
  walk(get(t, testId).token);
  return { out, kids };
};
const images = (t, testId) => descendants(t, testId).out.filter(n => n.role === "image");
const leafTexts = (t, testId, val) => {
  const { out, kids } = descendants(t, testId);
  return out.filter(n => n.text === val && !kids.get(n.token)?.length);
};
const insideRect = (p, b) => b.x < p.x && p.x < b.x + b.width && b.y < p.y && p.y < b.y + b.height;

test(
  "DropdownMenu roving, typeahead, shortcuts, checkbox/radio, background scroll, stale-paint removal, and descendants",
  { timeout: 60000 },
  async () => {
    // 1. Background wheel (closed & open), outside click dismiss, and disabled-row measurement
    const probe = await run("menu", "menu-wheel-measure", [
      cap("page-before"),
      wheelBg(80),
      adv(400),
      cap("page-after"),
      click("trigger"),
      adv(300),
      check("menu", "exists", true),
      check("print", "focused", true),
      cap("before-wheel"),
      wheelBg(80),
      adv(400),
      check("open", "text", "open"),
      cap("after-wheel"),
      click("outside"),
      check("open", "text", "closed"),
      adv(300),
      check("menu", "exists", false),
      check("outside", "focused", true),
    ]);
    const [pBefore, pAfter, wBefore, wAfter] = await Promise.all(
      ["page-before", "page-after", "before-wheel", "after-wheel"].map(n => tree(probe.out, n)),
    );
    assert.ok(get(pAfter, "page").boundsLogical.y < get(pBefore, "page").boundsLogical.y - 1);
    assert.ok(get(wAfter, "page").boundsLogical.y < get(wBefore, "page").boundsLogical.y - 1);
    assert.equal(get(wAfter, "menu").token, get(wBefore, "menu").token);
    assert.deepEqual(posOf(wAfter, "menu"), posOf(wBefore, "menu"));
    const disRect = get(wBefore, "disabled").boundsLogical;
    assert.equal(get(wBefore, "disabled").state.enabled, false);
    const disPt = { x: disRect.x + disRect.width / 2, y: disRect.y + disRect.height / 2 };

    // 2. Full roving, typeahead, activation, shortcut/indicator swaps, theme/DPI, exit/reopen & stale-paint removal
    const main = await run("menu", "menu-main", [
      check("menu", "exists", false),
      key("Tab"),
      check("trigger", "focused", true),
      key("ArrowUp"),
      check("print", "focused", true),
      check("menu", "role", "menu"),
      check("menu", "name", "Actions"),
      check("print", "role", "menuItem"),
      check("upload", "role", "menuItemCheckBox"),
      check("name", "role", "menuItemRadio"),
      check("disabled", "enabled", false),
      cap("first"),
      adv(300),
      cap("light"),
      key("ArrowDown"),
      check("properties", "focused", true),
      key("Home"),
      check("print", "focused", true),
      key("ArrowUp"),
      check("delete", "focused", true),
      key("ArrowDown"),
      check("print", "focused", true),
      key("End"),
      check("delete", "focused", true),
      key("Home"),
      char("p"),
      check("properties", "focused", true),
      char("p"),
      check("print", "focused", true),
      adv(1000),
      char("p"),
      check("properties", "focused", true),
      char("r"),
      check("print", "focused", true),
      char("o"),
      check("properties", "focused", true),
      adv(999),
      char("s"),
      check("properties", "focused", true),
      adv(1000),
      char("s"),
      check("save", "focused", true),
      char("s"),
      check("send", "focused", true),
      key("Tab"),
      check("send", "focused", true),
      key("Tab", ["Shift"]),
      check("send", "focused", true),
      adv(1000),
      char("p", ["Control"]),
      check("print", "focused", true),
      check("selections", "text", "0"),
      adv(1000),
      char("s"),
      char("s"),
      key("Space"),
      check("last", "text", "send"),
      check("selections", "text", "1"),
      check("open", "text", "open"),
      adv(1000),
      char(" "),
      char("Enter"),
      check("selections", "text", "1"),
      key("Enter"),
      check("selections", "text", "2"),
      moveTo("print"),
      check("print", "focused", true),
      moveTo("label"),
      check("menu", "focused", true),
      key("Tab"),
      check("print", "focused", true),
      move(disPt.x, disPt.y),
      ptr("pointer.down", disPt),
      ptr("pointer.up", disPt),
      check("selections", "text", "2"),
      ptr("pointer.down", "print"),
      check("selections", "text", "3"),
      check("print-count", "text", "1"),
      ptr("pointer.up", "print"),
      check("selections", "text", "3"),
      click("shortcuts"),
      check("shortcut-state", "text", "false"),
      cap("no-shortcut"),
      click("shortcuts"),
      click("upload"),
      check("upload-state", "text", "true"),
      check("check-count", "text", "1"),
      check("send", "text", "Upload"),
      adv(1000),
      char("u"),
      check("send", "focused", true),
      cap("checked"),
      click("upload"),
      click("upload"),
      check("check-count", "text", "3"),
      cap("rechecked"),
      click("name"),
      check("radio-changes", "text", "0"),
      key("ArrowDown"),
      key("Space"),
      check("sort", "text", "date"),
      check("radio-changes", "text", "1"),
      key("Space"),
      check("radio-changes", "text", "1"),
      cap("choices"),
      click("theme"),
      adv(300),
      cap("dark"),
      scaleTo(2),
      adv(50),
      cap("dense"),
      adv(1000),
      char("s"),
      key("Enter"),
      check("last", "text", "save"),
      check("open", "text", "closed"),
      check("menu", "exists", true),
      adv(40),
      click("trigger"),
      adv(300),
      check("print-count", "text", "1"),
      cap("reopened"),
      click("save"),
      adv(300),
      check("menu", "exists", false),
      check("trigger", "focused", true),
      move(760, 580),
      key("Space"),
      check("print", "focused", true),
      adv(300),
      check("print-count", "text", "0"),
      check("upload-state", "text", "true"),
      cap("fresh"),
      click("toggle-source"),
      check("trigger", "exists", false),
      check("menu", "exists", false),
      check("toggle-source", "focused", true),
      cap("removed"),
      click("toggle-source"),
      click("trigger"),
      adv(300),
      char("p"),
      check("properties", "focused", true),
    ]);
    const mf = Object.fromEntries(
      await Promise.all(
        [
          "first",
          "light",
          "no-shortcut",
          "checked",
          "rechecked",
          "choices",
          "dark",
          "dense",
          "reopened",
          "fresh",
        ].map(async n => [n, await tree(main.out, n)]),
      ),
    );
    assert.deepEqual(posOf(mf.first, "menu"), get(mf.light, "menu").boundsLogical);
    for (const [name, s] of [
      ["light", 1.75],
      ["dark", 1.75],
      ["dense", 2],
    ]) {
      const a = get(mf[name], "trigger").boundsLogical,
        p = posOf(mf[name], "menu"),
        tol = 1 / s + 0.001;
      assert.ok(Math.abs(p.x - a.x) <= tol && Math.abs(p.y - a.y - a.height - 4) <= tol);
    }
    for (const tid of ["menu", "print", "print-count", "check-count", "upload"]) {
      for (const n of ["checked", "rechecked", "choices", "dark", "dense", "reopened"])
        assert.equal(get(mf[n], tid).token, get(mf.light, tid).token);
    }
    assert.notEqual(get(mf.fresh, "menu").token, get(mf.light, "menu").token);
    const [cIcons, rIcons] = [images(mf.checked, "upload"), images(mf.rechecked, "upload")];
    assert.ok(
      cIcons.length === 1 &&
        rIcons.length === 1 &&
        rIcons[0].token !== cIcons[0].token &&
        rIcons[0].parent === cIcons[0].parent,
    );
    assert.equal(images(mf.choices, "date").length, 1);
    assert.equal(images(mf.choices, "name").length, 0);
    assert.equal(leafTexts(mf["no-shortcut"], "print", "Ctrl+P").length, 0);
    assert.equal(leafTexts(mf.light, "print", "Ctrl+P").length, 1);
    assert.equal(get(mf["no-shortcut"], "print-body").token, get(mf.light, "print-body").token);
    const remImg = await pngRgba(path.join(main.out, "captures/removed.png"));
    assert.equal(remImg.width, 1600);
    const px = (x, y) => [
      ...remImg.data.subarray((y * remImg.width + x) * 4, (y * remImg.width + x) * 4 + 4),
    ];
    const bg = px(16, 16),
      md = get(mf.fresh, "menu").boundsDevice;
    for (
      let y = Math.max(0, Math.floor(md.y - 48));
      y < Math.min(remImg.height, Math.ceil(md.y + md.height + 48));
      y += 8
    ) {
      for (
        let x = Math.max(0, Math.floor(md.x - 48));
        x < Math.min(remImg.width, Math.ceil(md.x + md.width + 48));
        x += 8
      )
        assert.deepEqual(px(x, y), bg);
    }

    // 3. Focused descendants and stopPropagation inside MenuTypeahead
    await run("menuDesc", "menu-descendants", [
      key("Tab"),
      key("Enter"),
      adv(300),
      check("row-a", "focused", true),
      moveTo("row-a"),
      key("Tab"),
      check("child", "focused", true),
      moveTo("label"),
      check("menu", "focused", true),
      key("Tab"),
      check("row-a", "focused", true),
      key("Tab"),
      check("child", "focused", true),
      key("Tab"),
      check("loose", "focused", true),
      key("Tab"),
      check("blocked", "focused", true),
      key("ArrowDown"),
      check("blocked", "focused", true),
      moveTo("row-a"),
      key("Tab"),
      key("ArrowDown"),
      check("row-b", "focused", true),
      key("Tab"),
      check("loose", "focused", true),
      key("Home"),
      check("row-a", "focused", true),
      key("Tab"),
      key("Tab"),
      check("loose", "focused", true),
      key("End"),
      check("row-c", "focused", true),
      key("Tab"),
      char("ArrowDown"),
      check("loose", "focused", true),
      key("ArrowUp"),
      check("row-b", "focused", true),
    ]);
  },
);

test(
  "Submenu keyboard/nesting, right+left edge corridors, leave-grace, DPI grace, controlled refusal, and initial 4-layer stack",
  { timeout: 60000 },
  async () => {
    // 1. Combined keyboard, 3-level nesting, exit/reopen/fresh, leaf selection, right+left probes, theme, scale & source removal
    const kb = await run("submenu", "submenu-kb-probe", [
      check("submenu", "exists", false),
      key("Tab"),
      key("ArrowDown"),
      check("before", "focused", true),
      key("ArrowDown"),
      check("branch", "focused", true),
      char("ArrowRight"),
      char("Enter"),
      char(" "),
      check("submenu", "exists", false),
      key("ArrowRight"),
      check("keep", "focused", true),
      check("submenu", "role", "menu"),
      check("submenu", "name", "Export"),
      cap("first", { requiredFrameTimeUs: 0 }),
      adv(300),
      cap("light"),
      key("Space"),
      check("sub-count", "text", "1"),
      key("ArrowDown"),
      key("Space"),
      check("pinned", "text", "true"),
      char("m"),
      check("deep-trigger", "focused", true),
      check("deep", "exists", false),
      key("ArrowRight"),
      check("leaf", "focused", true),
      check("deep", "role", "menu"),
      adv(300),
      key("Escape"),
      adv(300),
      check("deep", "exists", false),
      check("submenu", "exists", true),
      check("deep-trigger", "focused", true),
      key("ArrowLeft"),
      check("branch", "focused", true),
      adv(40),
      key("ArrowRight"),
      adv(300),
      check("sub-count", "text", "1"),
      cap("reopened"),
      moveTo("keep"),
      key("ArrowLeft"),
      adv(300),
      check("submenu", "exists", false),
      key("Space"),
      check("keep", "focused", true),
      adv(300),
      check("sub-count", "text", "0"),
      check("pinned", "text", "true"),
      cap("fresh"),
      // Leaf selection closes entire stack and restores trigger focus
      char("m"),
      key("ArrowRight"),
      key("Enter"),
      check("selections", "text", "1"),
      check("selected", "text", "PDF"),
      check("root-state", "text", "closed"),
      adv(300),
      check("menu", "exists", false),
      check("submenu", "exists", false),
      check("deep", "exists", false),
      check("root-trigger", "focused", true),
      // Flipped right-edge left-opening probe at scale 1.75
      click("edge"),
      click("root-trigger"),
      key("ArrowDown"),
      key("ArrowRight"),
      adv(300),
      cap("left"),
      key("Escape"),
      key("Escape"),
      adv(300),
      click("edge"),
      // Theme swap, scale 2, and source removal/restore
      click("root-trigger"),
      key("ArrowDown"),
      key("ArrowRight"),
      adv(300),
      cap("before-theme"),
      char("t"),
      key("Enter"),
      adv(300),
      cap("dark"),
      scaleTo(2),
      adv(300),
      cap("dense"),
      click("toggle-source"),
      adv(300),
      check("menu", "exists", false),
      check("submenu", "exists", false),
      check("toggle-source", "focused", true),
      click("toggle-source"),
      click("root-trigger"),
      key("ArrowDown"),
      key("Enter"),
      adv(300),
      cap("remounted"),
      char("k"),
      check("keep", "focused", true),
    ]);
    const sf = Object.fromEntries(
      await Promise.all(
        [
          "first",
          "light",
          "reopened",
          "fresh",
          "left",
          "before-theme",
          "dark",
          "dense",
          "remounted",
        ].map(async n => [n, await tree(kb.out, n)]),
      ),
    );
    const tol175 = 1 / 1.75 + 0.001;
    const rAnc = get(sf.light, "branch").boundsLogical,
      rPan = posOf(sf.light, "submenu");
    assert.ok(
      Math.abs(rPan.x - (rAnc.x + rAnc.width - 4)) <= tol175 && Math.abs(rPan.y - rAnc.y) <= tol175,
    );
    assert.deepEqual(
      [posOf(sf.first, "submenu").width, posOf(sf.first, "submenu").height],
      [get(sf.light, "submenu").boundsLogical.width, get(sf.light, "submenu").boundsLogical.height],
    );
    const lAnc = get(sf.left, "branch").boundsLogical,
      lPan = posOf(sf.left, "submenu");
    assert.ok(
      Math.abs(lPan.x - (lAnc.x - lPan.width + 4)) <= tol175 && Math.abs(lPan.y - lAnc.y) <= tol175,
    );
    for (const tid of ["submenu", "keep", "sub-count"]) {
      assert.equal(get(sf.reopened, tid).token, get(sf.light, tid).token);
      assert.notEqual(get(sf.fresh, tid).token, get(sf.light, tid).token);
      assert.equal(get(sf.dark, tid).token, get(sf["before-theme"], tid).token);
      assert.equal(get(sf.dense, tid).token, get(sf["before-theme"], tid).token);
    }
    assert.equal(get(sf.fresh, "branch").token, get(sf.light, "branch").token);
    assert.notEqual(get(sf.remounted, "root-trigger").token, get(sf.dense, "root-trigger").token);
    assert.equal(images(sf.dense, "flag").length, 1);

    // 2. Combined timing, flipped left corridor, right corridor, leave-grace cancel, DPI grace & outside dismiss
    const traj = (t, isLeft) => {
      const r = get(t, "branch").boundsLogical,
        s = get(t, "submenu").boundsLogical;
      const a = get(t, "after").boundsLogical,
        d = get(t, "disabled-branch").boundsLogical;
      const from = {
        x: isLeft ? Math.floor(r.x + r.width - 20) : Math.ceil(r.x + 20),
        y: Math.ceil(r.y + 4),
      };
      const toward = {
        x: Math.round(r.x + r.width * (isLeft ? 0.3 : 0.7)),
        y: Math.floor(a.y + a.height / 2),
      };
      const away = { x: from.x, y: toward.y };
      const u = (toward.x - from.x) / ((isLeft ? s.x + s.width : s.x) - from.x);
      assert.ok(
        insideRect(from, r) &&
          insideRect(toward, a) &&
          !insideRect(toward, s) &&
          u > 0 &&
          u < 1 &&
          from.y + u * (s.y - from.y) < toward.y &&
          toward.y < from.y + u * (s.y + s.height - from.y) &&
          insideRect(away, a) &&
          !insideRect(away, s),
      );
      return {
        from,
        toward,
        away,
        disabled: { x: d.x + d.width / 2, y: d.y + d.height / 2 },
      };
    };
    const right = traj(sf.light, false),
      left = traj(sf.left, true);
    const hover = await run("submenu", "submenu-hover-timing", [
      // Disabled press, short-hover cancel, primary press-up open, secondary ignore, source-removal timer cancel
      click("root-trigger"),
      adv(300),
      move(right.disabled.x, right.disabled.y),
      ptr("pointer.down", right.disabled),
      ptr("pointer.up", right.disabled),
      adv(200),
      check("disabled-submenu", "exists", false),
      move(right.from.x, right.from.y),
      adv(119),
      check("submenu", "exists", false),
      move(right.away.x, right.away.y),
      adv(200),
      check("submenu", "exists", false),
      move(right.from.x, right.from.y),
      ptr("pointer.down", right.from),
      check("submenu", "exists", false),
      ptr("pointer.up", right.from),
      check("submenu", "exists", true),
      move(760, 580),
      adv(480),
      check("submenu", "exists", false),
      move(right.from.x, right.from.y),
      ptr("pointer.down", right.from, "secondary"),
      ptr("pointer.up", right.from, "secondary"),
      check("submenu", "exists", false),
      move(right.from.x, right.from.y),
      click("toggle-source"),
      adv(300),
      check("submenu", "exists", false),
      click("toggle-source"),
      // Left-flipped corridor + leave-grace cancel + 180ms close
      click("edge"),
      click("root-trigger"),
      adv(300),
      move(left.from.x, left.from.y),
      adv(119),
      check("submenu", "exists", false),
      adv(1),
      check("submenu", "exists", true),
      adv(300),
      move(left.from.x, left.from.y),
      move(left.toward.x, left.toward.y),
      check("after", "focused", true),
      adv(500),
      check("submenu", "exists", true),
      moveTo("keep"),
      check("keep", "focused", true),
      move(left.from.x, left.from.y),
      move(left.away.x, left.away.y),
      adv(100),
      moveTo("keep"),
      adv(200),
      check("submenu", "exists", true),
      move(left.from.x, left.from.y),
      move(left.away.x, left.away.y),
      adv(179),
      check("sub-state", "text", "open"),
      adv(1),
      check("sub-state", "text", "closed"),
      adv(300),
      check("submenu", "exists", false),
      key("Escape"),
      adv(300),
      click("edge"),
      // Right corridor + leave-grace cancel + DPI scale grace + outside dismiss
      click("root-trigger"),
      adv(300),
      move(right.from.x, right.from.y),
      adv(119),
      check("submenu", "exists", false),
      adv(1),
      check("submenu", "exists", true),
      adv(300),
      move(right.from.x, right.from.y),
      move(right.toward.x, right.toward.y),
      check("after", "focused", true),
      adv(500),
      check("submenu", "exists", true),
      moveTo("keep"),
      move(right.from.x, right.from.y),
      move(right.away.x, right.away.y),
      adv(100),
      move(right.from.x, right.from.y),
      adv(200),
      check("submenu", "exists", true),
      move(right.away.x, right.away.y),
      adv(179),
      check("sub-state", "text", "open"),
      adv(1),
      check("sub-state", "text", "closed"),
      adv(300),
      check("submenu", "exists", false),
      move(right.from.x, right.from.y),
      adv(120),
      adv(300),
      check("submenu", "exists", true),
      cap("before-scale"),
      scaleTo(2),
      adv(500),
      check("submenu", "exists", true),
      check("sub-state", "text", "open"),
      cap("dpi-grace"),
      click("outside"),
      adv(300),
      check("submenu", "exists", false),
      check("menu", "exists", true),
      check("outside", "focused", true),
      click("outside"),
      adv(300),
      check("menu", "exists", false),
    ]);
    const [bScale, dGrace] = await Promise.all(
      ["before-scale", "dpi-grace"].map(n => tree(hover.out, n)),
    );
    assert.equal(get(dGrace, "submenu").token, get(bScale, "submenu").token);
    const stationary = { x: (right.from.x * 1.75) / 2, y: (right.from.y * 1.75) / 2 };
    assert.ok(
      !insideRect(stationary, get(dGrace, "branch").boundsLogical) &&
        !insideRect(stationary, get(dGrace, "submenu").boundsLogical),
    );

    // 3. Merged controlled DropdownMenu + checkbox/radio + MenuSub refusal
    const ctrl = await run("controlled", "menu-controlled", [
      check("menu", "exists", false),
      click("trigger"),
      check("root-requests", "text", "1"),
      check("menu", "exists", false),
      click("accept-root"),
      check("root-open", "text", "open"),
      adv(300),
      check("flag", "focused", true),
      cap("open"),
      key("Escape"),
      check("root-requests", "text", "2"),
      check("menu", "exists", true),
      click("flag"),
      check("checks", "text", "1"),
      check("root-requests", "text", "3"),
      click("radio-b"),
      check("radios", "text", "1"),
      check("root-requests", "text", "4"),
      cap("root-denied"),
      key("ArrowDown"),
      check("branch", "focused", true),
      check("submenu", "exists", false),
      key("ArrowRight"),
      check("sub-requests", "text", "1"),
      key("Space"),
      check("sub-requests", "text", "2"),
      char("Enter"),
      check("sub-requests", "text", "2"),
      key("Enter"),
      check("sub-requests", "text", "3"),
      check("submenu", "exists", false),
      click("accept-sub"),
      check("sub-open", "text", "open"),
      adv(300),
      check("keep", "focused", true),
      cap("sub-open"),
      char("ArrowLeft"),
      check("sub-requests", "text", "3"),
      key("ArrowLeft"),
      check("sub-requests", "text", "4"),
      check("sub-last", "text", "closed"),
      check("keep", "focused", true),
      key("Escape"),
      check("sub-requests", "text", "5"),
      check("keep", "focused", true),
      click("outside"),
      check("sub-requests", "text", "6"),
      check("submenu", "exists", true),
      cap("sub-denied"),
      click("accept-sub"),
      adv(300),
      check("submenu", "exists", false),
      check("menu", "exists", true),
      click("accept-root"),
      adv(300),
      check("menu", "exists", false),
    ]);
    const [cOpen, cDenied, sOpen, sDenied] = await Promise.all(
      ["open", "root-denied", "sub-open", "sub-denied"].map(n => tree(ctrl.out, n)),
    );
    assert.equal(get(cDenied, "menu").token, get(cOpen, "menu").token);
    assert.equal(images(cDenied, "flag").length, 1);
    assert.equal(images(cDenied, "radio-a").length, 1);
    assert.equal(images(cDenied, "radio-b").length, 0);
    assert.equal(get(sDenied, "submenu").token, get(sOpen, "submenu").token);

    // 4. Default-open Dialog -> DropdownMenu -> MenuSub -> MenuSub stack + active-exit teardown
    await run("initial", "menu-initial-stack", [
      check("dialog", "exists", true),
      check("menu", "exists", true),
      check("submenu", "exists", true),
      check("deep", "exists", true),
      check("leaf", "focused", true),
      adv(300),
      key("ArrowLeft"),
      check("deep-trigger", "focused", true),
      adv(300),
      check("deep", "exists", false),
      check("submenu", "exists", true),
      key("ArrowLeft"),
      check("branch", "focused", true),
      adv(300),
      check("submenu", "exists", false),
      check("menu", "exists", true),
      key("Escape"),
      adv(300),
      check("menu", "exists", false),
      check("dialog", "exists", true),
      click("prepare"),
      check("root-trigger", "focused", true),
      key("Enter"),
      check("keep", "focused", true),
      click("keep"),
      check("count", "text", "1"),
      check("menu", "exists", true),
      key("Escape"),
      adv(300),
      check("menu", "exists", false),
      check("root-trigger", "focused", true),
      key("Enter"),
      key("Escape"),
      key("Escape"),
      adv(300),
      check("dialog", "exists", false),
      // Reopen full 4-layer stack and exit with active stack for clean teardown
      click("dialog-trigger"),
      adv(300),
      check("menu", "exists", true),
      check("keep", "focused", true),
      key("ArrowDown"),
      key("ArrowRight"),
      adv(40),
      key("ArrowRight"),
      adv(300),
      check("deep", "exists", true),
      check("leaf", "focused", true),
    ]);
  },
);

test(
  "headless Menu primitives: 3-level Portal close veto + DPI corridor, and Wayland PopupSurface tray + nested submenus",
  { timeout: 60000 },
  async () => {
    // 1. 3-level Portal submenu primitives
    await run(
      "primPortal",
      "prim-portal",
      [
        adv(30),
        click("toggle-veto"),
        click("reopen-root"),
        check("l0-before", "focused", true),
        key("ArrowDown"),
        key("ArrowRight"),
        check("l1-item", "focused", true),
        key("ArrowDown"),
        key("Enter"),
        check("l2-item", "focused", true),
        key("ArrowDown"),
        key("Space"),
        check("l3-leaf", "focused", true),
        check("state-stack", "text", "1,1,1,1"),
        key("ArrowLeft"),
        check("state-stack", "text", "1,1,1,1"),
        check("l3-leaf", "focused", true),
        key("Escape"),
        check("state-stack", "text", "1,1,1,1"),
        check("l3-leaf", "focused", true),
        key("ArrowDown"),
        key("Enter"),
        key("ArrowUp"),
        check("l3-leaf", "focused", true),
        key("Escape"),
        check("state-stack", "text", "1,1,1,0"),
        check("l3-trigger", "focused", true),
        key("Escape"),
        check("state-stack", "text", "1,1,0,0"),
        check("l2-trigger", "focused", true),
        key("Escape"),
        check("state-stack", "text", "1,0,0,0"),
        check("l1-trigger", "focused", true),
        key("Escape"),
        check("state-stack", "text", "0,0,0,0"),
        click("reopen-root"),
        moveTo("l1-trigger"),
        adv(120),
        check("state-stack", "text", "1,1,0,0"),
        check("l1-trigger", "focused", true),
        move(60, 140),
        scaleTo(2),
        adv(40),
        move(140, 164),
        adv(250),
        check("state-stack", "text", "1,1,0,0"),
      ],
      { width: 820, height: 360, requiredCapabilities: [] },
    );

    // 2. Wayland LayerSurface + PopupSurface tray menu (roving/checkbox/radio/Escape) + nested child PopupSurface submenus + popupDone
    const monitor = {
      id: "primary",
      name: "Primary",
      x: 0,
      y: 0,
      width: 800,
      height: 600,
      scale: 1,
      refreshRateMilliHz: 60000,
    };
    const pop = await run(
      "primPopup",
      "prim-popup",
      [
        { id: id(), op: "monitors.set", monitors: [monitor] },
        adv(40),
        check("status-open", "text", "1,0,0"),
        // Autofocus item-refresh -> Enter, ArrowDown skips item-disabled -> item-mute checkbox, click radio-perf
        key("Enter", undefined, "parent-menu"),
        check("status-action", "text", "refresh"),
        key("ArrowDown", undefined, "parent-menu"),
        key("Enter", undefined, "parent-menu"),
        check("status-muted", "text", "true"),
        click("radio-perf", "parent-menu"),
        check("status-profile", "text", "performance"),
        cap("updated", { surface: "parent-menu" }),
        // Hover open child-sub-a without focus steal, 180ms leave-grace cancel on child enter, sibling replacement
        moveTo("sub-a-trigger", "parent-menu"),
        adv(120),
        adv(30),
        check("status-open", "text", "1,1,0"),
        check("sub-a-trigger", "focused", true, "parent-menu"),
        moveTo("item-refresh", "parent-menu"),
        adv(100),
        check("status-open", "text", "1,1,0"),
        moveTo("sub-a-item", "child-sub-a"),
        adv(250),
        check("status-open", "text", "1,1,0"),
        moveTo("sub-b-trigger", "parent-menu"),
        adv(120),
        adv(30),
        check("status-open", "text", "1,0,1"),
        // Escape closes child-sub-b only, second Escape dismisses parent-menu
        key("Escape", undefined, "parent-menu"),
        adv(30),
        check("status-open", "text", "1,0,0"),
        key("Escape", undefined, "parent-menu"),
        adv(30),
        check("status-open", "text", "0,0,0"),
        // Reopen, open child-sub-a via ArrowRight, and reconcile native popupDone idempotently without late focus
        click("reopen-parent"),
        adv(30),
        check("status-open", "text", "1,0,0"),
        moveTo("sub-a-trigger", "parent-menu"),
        key("ArrowRight", undefined, "parent-menu"),
        adv(30),
        check("status-open", "text", "1,1,0"),
        { id: id(), op: "popupDone", surface: "child-sub-a" },
        adv(30),
        check("status-open", "text", "1,0,0"),
        { id: id(), op: "popupDone", surface: "parent-menu" },
        adv(30),
        check("status-open", "text", "0,0,0"),
        check("status-dismiss", "text", "1,1"),
        check("status-late-focus", "text", "0"),
      ],
      { width: 360, height: 220, requiredCapabilities: [] },
    );
    const updatedTree = await tree(pop.out, "surfaces/parent-menu/updated");
    assert.equal(get(updatedTree, "item-mute").text, "Muted [x]");
  },
);

test(
  "ContextMenu point anchoring/edge flip/touch long-press/openAt and Menubar horizontal roving/hover swaps",
  { timeout: 60000 },
  async () => {
    // 1. ContextMenu
    const bx = 170,
      by = 170;
    const ctx = await run("contextMenu", "context-menu", [
      check("menu", "exists", false),
      clickAt(220, 200, "secondary"),
      check("open-state", "text", "open"),
      check("menu", "role", "menu"),
      cap("first"),
      adv(300),
      cap("settled"),
      clickAt(150, 380, "primary"),
      adv(300),
      check("menu", "exists", false),
      clickAt(740, 540, "secondary"),
      adv(300),
      check("menu", "exists", true),
      cap("edge-flipped"),
      key("Escape"),
      adv(300),
      check("menu", "exists", false),
      move(15, 15),
      touch("pointer.down", bx, by),
      adv(200),
      check("menu", "exists", false),
      adv(350),
      check("open-state", "text", "open"),
      check("menu-req", "text", `${bx},${by}:touch`),
      adv(300),
      cap("touch"),
      touch("pointer.up", bx, by),
      check("btn-clicks", "text", "0"),
      check("menu", "exists", true),
      key("End"),
      key("ArrowRight"),
      adv(150),
      check("export-menu", "exists", true),
      key("Enter"),
      adv(300),
      check("menu", "exists", false),
      check("last-action", "text", "export-png"),
      click("place-btn"),
      adv(300),
      check("menu", "exists", true),
      cap("place-open"),
      click("grid"),
      check("last-action", "text", "grid-on"),
      check("menu", "exists", true),
      click("zoom-200"),
      adv(300),
      check("last-action", "text", "zoom-200"),
      check("menu", "exists", false),
    ]);
    const [cFirst, cSettled, cEdge, cTouch, cPlace] = await Promise.all(
      ["first", "settled", "edge-flipped", "touch", "place-open"].map(n => tree(ctx.out, n)),
    );
    const tol = 1 / 1.75 + 0.001,
      ptTol = 1 + tol;
    assert.ok(
      get(cSettled, "area").boundsLogical.x >= 79 &&
        insideRect({ x: bx, y: by }, get(cSettled, "canvas-btn").boundsLogical),
    );
    assert.deepEqual(posOf(cFirst, "menu"), get(cSettled, "menu").boundsLogical);
    const p1 = posOf(cSettled, "menu"),
      edge = posOf(cEdge, "menu"),
      pt = posOf(cTouch, "menu"),
      pl = posOf(cPlace, "menu");
    assert.ok(Math.abs(p1.x - 220) <= ptTol && Math.abs(p1.y - 200) <= ptTol);
    assert.ok(
      edge.x >= 8 - tol &&
        edge.y >= 8 - tol &&
        edge.x + edge.width <= 792 + tol &&
        edge.y + edge.height <= 592 + tol,
    );
    assert.ok(Math.abs(pt.x - bx) <= ptTol && Math.abs(pt.y - by) <= ptTol);
    assert.ok(Math.abs(pl.x - 320) <= ptTol && Math.abs(pl.y - 240) <= ptTol);

    // 2. Menubar
    const mb = await run("menubar", "menubar", [
      check("bar", "role", "menuBar"),
      check("file-trigger", "role", "menuItem"),
      check("tools-trigger", "enabled", false),
      moveTo("edit-trigger"),
      moveTo("view-trigger"),
      check("edit-content", "exists", false),
      check("view-content", "exists", false),
      click("file-trigger"),
      adv(250),
      check("file-content", "role", "menu"),
      check("file-new", "focused", true),
      cap("file-open"),
      char("o"),
      check("file-open", "focused", true),
      key("ArrowDown"),
      key("ArrowRight"),
      adv(150),
      check("file-export-sub", "exists", true),
      key("Escape"),
      adv(300),
      check("file-export-sub", "exists", false),
      check("file-content", "exists", true),
      key("Escape"),
      adv(20),
      check("file-content", "exists", false),
      check("file-trigger", "focused", true),
      key("ArrowRight"),
      check("edit-trigger", "focused", true),
      check("edit-content", "exists", false),
      key("ArrowDown"),
      adv(250),
      check("edit-undo", "focused", true),
      key("ArrowRight"),
      adv(250),
      check("edit-content", "exists", false),
      check("tools-content", "exists", false),
      check("view-wrap", "focused", true),
      cap("view-swapped"),
      key("Space"),
      check("wrap-state", "text", "true"),
      check("view-content", "exists", true),
      key("ArrowDown"),
      key("ArrowDown"),
      check("layout-split", "focused", true),
      key("Enter"),
      adv(250),
      check("layout-state", "text", "split"),
      check("view-content", "exists", false),
      check("view-trigger", "focused", true),
      click("file-trigger"),
      adv(250),
      moveTo("edit-trigger"),
      adv(250),
      check("file-content", "exists", false),
      check("edit-undo", "focused", true),
      cap("hover-edit"),
      click("outside"),
      adv(250),
      check("edit-content", "exists", false),
      check("outside", "focused", true),
      check("outside-clicks", "text", "1"),
      click("view-trigger"),
      adv(250),
      check("view-content", "exists", true),
      click("view-trigger"),
      adv(250),
      check("view-content", "exists", false),
    ]);
    for (const [fn, trig, cont] of [
      ["file-open", "file-trigger", "file-content"],
      ["view-swapped", "view-trigger", "view-content"],
      ["hover-edit", "edit-trigger", "edit-content"],
    ]) {
      const t = await tree(mb.out, fn),
        a = get(t, trig).boundsLogical,
        p = posOf(t, cont);
      assert.ok(Math.abs(p.x - a.x) <= tol && Math.abs(p.y - a.y - a.height - 4) <= tol);
    }
  },
);

test(
  "CommandPalette virtualized filter/nav/empty/provider-isolation and 2D createVirtualFocus VirtualGrid",
  { timeout: 60000 },
  async () => {
    const cpCaps = [
      "pixels",
      "virtual-time",
      "selectors.test-id",
      "input.pointer",
      "input.keyboard",
      "input.text",
      "tree.inspect",
      "surface.resize",
    ];
    const inspectList = (t, listId) => {
      const list = get(t, listId),
        sub = descendants(t, listId).out;
      const count = sub.filter(
        n =>
          typeof n.role === "string" &&
          n.role.toLowerCase().replaceAll("_", "") === "listboxoption",
      ).length;
      const joined = sub
        .map(n => n.text ?? n.name)
        .filter(v => typeof v === "string" && v.length > 0)
        .join(" | ");
      return {
        count,
        joined,
        scrollY: list.scrollMetrics?.offset?.y ?? list.scrollMetrics?.offsetY ?? 0,
      };
    };

    // 1. Collapsed single CommandPalette run: filter/stable-active/fuzzy/empty/Escape -> virtualized End/Home/disabled-skip/Enter -> ScopeB isolation
    const pal = await run(
      "palette",
      "command-palette",
      [
        resize(900, 660),
        adv(60),
        click("cp-trigger-a"),
        adv(60),
        check("cp-dialog-a", "exists", true),
        check("cp-input-a", "focused", true),
        check("cp-active-id", "text", "cmd-00"),
        cap("open-initial"),
        key("ArrowDown"),
        adv(30),
        check("cp-active-id", "text", "cmd-02"),
        commitText("Workspace"),
        adv(40),
        check("cp-active-id", "text", "cmd-02"),
        key("Home"),
        adv(20),
        check("cp-active-id", "text", "cmd-02"),
        key("End"),
        adv(20),
        check("cp-active-id", "text", "cmd-02"),
        char("a", ["Control"]),
        key("Backspace"),
        adv(20),
        commitText("ows"),
        adv(40),
        check("cp-active-id", "text", "cmd-02"),
        commitText("zzzzz"),
        adv(40),
        check("cp-empty-a", "text", "No commands match"),
        check("cp-active-id", "text", "none"),
        check("cp-input-a", "focused", true),
        key("Escape"),
        adv(300),
        check("cp-dialog-a", "exists", false),
        check("cp-trigger-a", "focused", true),
        check("cp-log", "text", "executions:0:none"),
        // Reopen fresh -> End scrolls to bottom (cmd-dyn-a), ArrowUp skips disabled cmd-38, Home returns to top, Enter invokes once
        click("cp-trigger-a"),
        adv(60),
        check("cp-active-id", "text", "cmd-00"),
        key("End"),
        adv(40),
        check("cp-active-id", "text", "cmd-dyn-a"),
        cap("after-end"),
        key("ArrowUp"),
        adv(30),
        check("cp-active-id", "text", "cmd-35"),
        key("ArrowUp"),
        adv(30),
        check("cp-active-id", "text", "cmd-32"),
        key("Home"),
        adv(40),
        check("cp-active-id", "text", "cmd-00"),
        cap("after-home"),
        key("ArrowDown"),
        adv(30),
        check("cp-active-id", "text", "cmd-02"),
        key("Enter"),
        adv(300),
        check("cp-log", "text", "executions:1:cmd-02"),
        check("cp-dialog-a", "exists", false),
        check("cp-trigger-a", "focused", true),
        // Sibling CommandPaletteProvider isolation
        click("cp-trigger-b"),
        adv(60),
        check("cp-dialog-b", "exists", true),
        check("cp-input-b", "focused", true),
        check("cp-active-id", "text", "scope-b-only"),
        cap("scope-b-open"),
        key("Enter"),
        adv(300),
        check("cp-dialog-b", "exists", false),
        check("cp-trigger-b", "focused", true),
        check("cp-log", "text", "executions:2:scope-b-only"),
      ],
      { requiredCapabilities: cpCaps },
    );
    const [initT, endT, homeT, scopeBT] = await Promise.all(
      ["open-initial", "after-end", "after-home", "scope-b-open"].map(n => tree(pal.out, n)),
    );
    const initL = inspectList(initT, "cp-list-a"),
      endL = inspectList(endT, "cp-list-a"),
      homeL = inspectList(homeT, "cp-list-a"),
      bL = inspectList(scopeBT, "cp-list-b");
    assert.ok(
      initL.joined.includes("Alpha Workspace Overview") &&
        initL.joined.includes("Ctrl") &&
        initL.joined.includes("P") &&
        initL.count > 0 &&
        initL.count < 25,
    );
    assert.ok(endL.joined.includes("Dynamic Scope A Probe") && endL.scrollY > 200);
    assert.equal(homeL.scrollY, 0);
    assert.ok(
      bL.count === 1 &&
        bL.joined.includes("Scope B Isolated Command") &&
        !bL.joined.includes("Alpha Workspace Overview"),
    );

    // 2. 2D createVirtualFocus VirtualGrid
    await run(
      "vfGrid",
      "vf-grid-2d",
      [
        resize(600, 320),
        adv(60),
        check("vf-search", "focused", true),
        check("vf-active-id", "text", "tile-00"),
        check("vf-node-mounted", "text", "mounted"),
        key("ArrowRight"),
        adv(20),
        check("vf-active-id", "text", "tile-02"),
        key("End"),
        adv(20),
        check("vf-active-id", "text", "tile-05"),
        key("ArrowDown"),
        key("ArrowDown"),
        key("ArrowDown"),
        key("ArrowDown"),
        key("ArrowDown"),
        adv(60),
        check("vf-active-id", "text", "tile-31"),
        check("vf-node-mounted", "text", "mounted"),
        check("vf-search", "focused", true),
        key("ArrowUp"),
        adv(30),
        check("vf-active-id", "text", "tile-29"),
        key("Enter"),
        adv(30),
        check("vf-activated", "text", "tile-29"),
        check("vf-search", "focused", true),
        commitText("hi"),
        char(" "),
        key("ArrowLeft"),
        adv(30),
        check("vf-active-id", "text", "tile-29"),
        check("vf-search", "focused", true),
      ],
      { requiredCapabilities: cpCaps },
    );
  },
);
