# UI SDK and styling specification

This specification defines `@hewel/zgui`, native elements and events, styling and Stylo fast paths, Oxlint presets, `@hewel/zgui/router`, `@hewel/zgui/components`, and `@hewel/zgui/primitives`.

## Native elements and handle model

`@hewel/zgui` exports twelve intrinsic native elements: `<box>`, `<row>`, `<column>`, `<stack>`, `<text>`, `<label>`, `<scroll>`, `<control>`, `<field>`, `<editor>`, `<image>`, and `<vector>`.

- **Owner-scoped handles.** Native nodes belong to the Solid owner that mounts them. A removed node becomes invalid at the end of its bridge turn. Passing fabricated, foreign-session, foreign-generation, or stale handles to bridge queries throws.
- **Childless replaced elements.** `<field>`, `<editor>`, `<image>`, `<Image>`, and `<vector>` reject children in TypeScript types and at runtime.
- **Subtree isolation (`inert`).** Binding `inert={true}` removes a subtree from hit testing, pointer capture, keyboard focus, and AccessKit projection while layout, paint, CSS transitions, and `createSpring` keep running. On retained exit animations, bind `inert={!presence.present()}` so reopening restores interaction immediately.
- **Semantic relations.** `ariaActiveDescendant`, `ariaControls`, `ariaDescribedBy`, `ariaLabelledBy`, `ariaOwns`, `ariaPopupFor`, and `ariaRadioGroup` accept native node handles (never DOM string IDs). `ariaKeyShortcuts` sets accessibility metadata without registering a hotkey.
- **Node queries.** `getWindowRect(node)` returns the last completed frame's window-relative CSS rectangle without forcing layout. `getLayoutMetrics(node)` returns border box, content box, padding, border, margin, content size, scroll overflow flags, `textTruncated`, `visible`, `display`, and `position`. `precedes(a, b)` checks live native tree order. `getTextContent(node)` returns raw subtree text. `observeGeometry(node, kind, callback)` delivers post-layout snapshots for `borderBox`, `borderSize`, `contentSize`, `scrollPosition`, and `viewport` (bounded to 4x the native node limit).

## Input, editing, selection, and drag-and-drop

- **Events and synchronous authority.** Event handlers accept functions or `null` and support a `Capture` suffix. `preventDefault()`, `stopPropagation()`, `stopImmediatePropagation()`, `activateNow()`, `capturePointer()`, and `releasePointer()` work only during the synchronous handler and throw after it returns.
- **Keyboard, IME, and lock keys.** `NativeKeyEvent.character` carries exact `Key::Character` text and is `null` for named keys including Space. `NativeKeyEvent.isComposing` reports live IME preedit state so shortcuts can guard against preedit keys. Capture-phase Escape dismiss skips composing Escape keys automatically. `NativeEvent.modifiers` includes `capsLock` and `numLock` queue-time snapshots.
- **Wheel, pinch, and scroll.** `onWheel` reports `delta` in `"pixels"` or `"lines"`. `onPinch` reports Wayland touchpad pinch gestures (`NativePinchEvent`). `scrollTo`, `scrollBy`, and `scrollIntoView` downgrade `"smooth"` to `"instant"` when `getReducedMotion()` is active. `lockScroll(node)` freezes the window root scroller without mutating DOM overflow styles.
- **Native text controls.** `TextField` (`<field>`) and `TextArea` (`<editor>`) own native editing, caret, selection, and IME composition. `value` is controlled, and `defaultValue` is initial-only. All JS selection APIs (`NativeValueEvent.selection`, `getSelection`, `setSelection`, `selectAll`) use JavaScript UTF-16 code-unit offsets converted to and from Rust UTF-8 bytes in `crates/ui-bridge`. Setting `secure` on `<field>` masks painted and accessibility text and blocks offscreen capture of the subtree.
- **Read-only cross-block document selection.** Set `documentSelection` with CSS `user-select: text` on a container to allow cross-block `<text>` drag selection. `getDocumentSelection`, `setDocumentSelection`, `selectDocumentAll`, and `clearDocumentSelection` operate in UTF-16 offsets. Copies follow document order without adding newlines for soft wraps and skip editable or secure descendants.
- **Drag-and-drop.** `startInternalDrag` hit-tests live targets through `Window::chain_at` and cancels on node detach or session retirement. `startOutboundDrag` requires a live press and defaults to Copy. Opt into Move with `allowedEffects` and observe the committed action on `onEnd.effect`. External `onDrop` exposes the committed `effect`, regular `files`, read-only `directories`, and `systemEntries` (when `capabilities.systemFiles.read` is enabled). Hover exposes MIME types without revealing paths or handles.

## Graphics, motion, and collections

- **Native images.** `<Image src="..." />` and `<image src="..." />` accept sealed package asset paths, capability-granted `file://` URIs, `ImageHandle.src` (`zgui-blob://`), and `FrameStreamHandle.src`. Async `src` swaps retain the outgoing tile until the replacement attaches or fails.
- **Vectors and retained canvas.** `<vector>` paints `canvas`, `svg`, or `d` in that precedence order. Inline SVG rejects DTDs, `<image>`, and `<feImage>`. `createCanvasScene()` updates retained geometry (`rect`, `roundedRect`, `circle`, `arc`, `path`, linear and radial gradients, dashed strokes) via `scene.update(commands, transform?)`, accepting either declarative JS command objects or a packed `ZCV1` `Uint8Array` built by `createCanvasBuffer()` (up to 1 MiB; also available from the worker-safe `@hewel/zgui/canvas-buffer` subpath for compute workers) and either a 6-number tuple or 6-float `Float32Array` transform. Pass `null` for `commands` for a view-only transform update. Limits per update: 4,096 shapes and 16,384 path segments. Limits per session: 256 scenes, 8,192 shapes, and 32,768 path elements.
- **Imperative transforms.** `setTransformOverride(node, { x, y, scale } | null)` replaces the CSS transform for painting and hit testing without triggering a Stylo restyle or Taffy relayout.
- **Spring motion.** `createSpring(target, options?)` drives spring physics on a shared per-bridge rAF ticker with `settled`, `jump`, `impulse`, `configure`, and `ignoreReducedMotion`. When reduced motion applies, the spring snaps directly to `target()` without queuing frames. `getReducedMotion()` follows the host. `setReducedMotion(boolean | null)` overrides it per session.
- **Animations.** `isAnimating(node)` checks running animations and transitions on the node and its `::before` and `::after` pseudos. All eight animation and transition lifecycle handlers expose `elapsedTime` in seconds and `timestamp` in monotonic milliseconds.
- **Virtual collections.** `VirtualList` requires either fixed positive `itemHeight` or measured `estimatedItemHeight`, anchors the viewport on upstream row height changes, compresses virtual extents above 4,000,000 px, and exposes `scrollToIndex(index, { align, behavior })`. `VirtualGrid` uses fixed cell height.
- **Memory router (`@hewel/zgui/router`).** `createRouter(routes)` infers typed route paths and parameters for scoped, multi-instance `<RouterProvider>`, `<Outlet>`, `<Link>`, `useNavigate`, `useParams`, `useSearchParams`, `useBeforeLeave`, and `bindControlNavigation`.

## Styling and Stylo fast paths

Put static layout, tokens, finite states, and interaction pseudo-classes in `src/app.css` and locally scoped `*.module.css` files. Reserve inline `style={{ ... }}` (`NativeStyle`) for continuous runtime values such as spring transforms, split ratios, progress widths, Popper coordinates, and dynamic `--*` variables.

### Cascade order and `lightningcss-v1` subset

Host defaults provide an edge-to-edge zero-margin canvas. Author stylesheets resolve in this fixed order:

1. `@layer zgui.ua` (host root defaults where mount roots fill fixed surfaces and stay intrinsic on auto-height popups)
2. `@layer zgui.tokens` (`ThemeProvider` color scheme and `--zui-*` tokens)
3. `@layer zgui.components` (statically hoisted `components.css` for imported `@hewel/zgui/components`)
4. Global `src/app.css` (unlayered)
5. Scoped `*.module.css` (unlayered, hashed with `[hash]_[local]` from checkout-independent module identity)
6. Inline `style` (`StyleOwner::Application`, isolated from SDK `Defaults` and `Invariants`)

Lightning CSS runs with `targets: null`, `dashedIdents: false`, and CSS nesting flattened. `packages/build/src/css.ts` rejects `@import`, `url()`, `image-set()`, `-webkit-image-set()`, `@font-face`, `@container`, `@media (prefers-reduced-motion: ...)`, all `@property` rules, `html[dir]`, CSS Modules `composes`, ICSS `:import` and `:export`, and `@value`. Compose multiple classes in TSX with `cx(...)` onto `class`. `className` is unsupported.

Scroll containers default to `--zgui-scrollbar-mode: classic` and accept inherited `--zgui-scrollbar-mode: overlay` for zero-gutter auto-hiding floating scrollbars (4 px resting, 6 px hovered or dragged, 800 ms hold, 200 ms fade, click pass-through when hidden).

### `NativeStyle` contract and unitless properties

Every `style="..."` or `style={{ ... }}` write replaces the entire `StyleOwner::Application` block atomically after validation (`STYLE_NAME_INVALID`, `STYLE_VALUE_INVALID`, `STYLE_PARSE_INVALID`). Emit dynamic ordinary properties and dynamic `--*` variables together in one `style` update so one write does not clear the other.

Finite JavaScript numbers are valid only for `--*` custom properties and these ten unitless CSS properties (kebab-case or camelCase): `opacity`, `flex`, `flex-grow`, `flex-shrink`, `font-weight`, `line-height`, `z-index`, `order`, `animation-iteration-count`, and `scale`. All lengths, angles, `translate`, and `rotate` require explicit CSS strings such as `"100px"` or `"0deg"`.

### Stylo 0.19 fast paths and frame damage

- **Style sharing.** `SharedStyles` and `CascadeMemo` share resolved styles across identical rows and siblings, but both bail out when `element.style_attribute().is_some()`. Moving static properties into CSS classes unlocks both caches.
- **Custom property Bloom filter.** `zgui-style` tracks changed `--*` variables with a 64-bit subtree reader Bloom filter and skips subtrees that do not call `var(...)`. Changing more than 16 custom properties at once or changing any `--zgui-*` framework property falls back to a full subtree recascade. `--zui-*` theme variables stay on the targeted filter path.
- **Dependency filtering.** `StyleDependencies` skips mutations to classes, attributes, or states referenced by no active rule. Prefer `:hover` and `:focus-visible` over mirroring hover into JS `data-*` attributes. Reserve `mountStylesheet` and `mountShellStylesheet` for dynamic runtime CSS because adding or removing a sheet rebuilds `Stylist` indexes for that frame.
- **Wide-tree layout and hit testing.** `zgui-layout` diffs wide sibling lists with a forward-only per-parent cursor (avoiding O(N²) tail scans) and stores STR R-tree nodes inline with `SmallVec` under a cold-mount bulk rebuild latch.

| Changed properties                                        | Engine damage                    | Pipeline work                                                       |
| --------------------------------------------------------- | -------------------------------- | ------------------------------------------------------------------- |
| `display`, `position`, `::before`, `::after`              | `RELAYOUT`, `REBUILD_BOX`        | Rebuilds layout boxes (`display: none` clears descendant styles)    |
| `font-*` shaping properties                               | `RELAYOUT`, `RESHAPE`, `REBREAK` | Taffy relayout, Parley text shaping, and line breaking              |
| `width`, `height`, `padding`, `margin`, `text-align`      | `RELAYOUT`, `REBREAK`            | Taffy relayout and Parley line re-breaking                          |
| `transform`, `translate`, `scale`, `rotate`, `box-shadow` | `REFRAGMENT`, `REHIT`, `REPAINT` | Skips layout and text work; updates fragments, hit index, and paint |
| `z-index`, `isolation`                                    | `RESTACK`, `REHIT`, `REPAINT`    | Updates stacking order, hit index, and paint                        |
| `opacity`, `color`, `background-color`                    | `REPAINT`                        | Updates paint or text brush slots in place                          |

### Oxlint presets

- `@hewel/zgui/oxlint/recommended` enables Solid 2.0 reactivity rules (`eslint-plugin-solid` `0.20.1`), `zgui/no-solid-web-imports`, `zgui/no-static-component-stylesheet`, and the three memory guardrail rules.
- `@hewel/zgui/oxlint/strict` extends `recommended` and adds `zgui/prefer-stylesheet`, flagging static inline styles and finite static ternaries on native elements and `@hewel/zgui` components.

## Components and headless primitives

### Styled components (`@hewel/zgui/components`)

All styled components share native `Portal` bands (`content`, `popover`, `modal`, `toast`), `FocusScope` traps, `DismissableLayer` arbitration, `ThemeProvider` token propagation across portals, and statically hoisted `components.css` rules.

| Category            | Exports                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                               |
| ------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Theming and icons   | `ThemeProvider`, `useTheme`, `themeTokens`, `Icon`                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                    |
| Actions and layout  | `Button`, `ButtonGroup`, `ButtonGroupText`, `ButtonGroupSeparator`, `Badge`, `Card`, `CardHeader`, `CardTitle`, `CardDescription`, `CardAction`, `CardContent`, `CardFooter`, `Separator`, `Kbd`, `KbdGroup`, `AspectRatio`, `SplitPane`, `SplitPanePanel`, `SplitPaneHandle`, `Item`, `ItemGroup`, `ItemSeparator`, `ItemMedia`, `ItemContent`, `ItemTitle`, `ItemDescription`, `ItemActions`, `ItemHeader`, `ItemFooter`                                                                                                                                                                                                                            |
| Forms and inputs    | `Input`, `Textarea`, `Label`, `Checkbox`, `Switch`, `Toggle`, `RadioGroup`, `RadioGroupItem`, `ToggleGroup`, `ToggleGroupItem`, `Slider`, `InputGroup`, `InputGroupAddon`, `InputGroupText`, `InputGroupButton`, `InputGroupInput`, `InputGroupTextarea`, `Select`, `Combobox`, `Calendar`, `DatePicker`                                                                                                                                                                                                                                                                                                                                              |
| Feedback and status | `Alert`, `AlertTitle`, `AlertDescription`, `Avatar`, `AvatarImage`, `AvatarFallback`, `AvatarBadge`, `AvatarGroup`, `AvatarGroupCount`, `Empty`, `EmptyHeader`, `EmptyMedia`, `EmptyTitle`, `EmptyDescription`, `EmptyContent`, `Progress`, `Skeleton`, `Spinner`, `ToastProvider`, `useToast`, `toast`                                                                                                                                                                                                                                                                                                                                               |
| Navigation and data | `Breadcrumb`, `BreadcrumbList`, `BreadcrumbItem`, `BreadcrumbLink`, `BreadcrumbPage`, `BreadcrumbSeparator`, `BreadcrumbEllipsis`, `Tabs`, `TabsList`, `TabsTrigger`, `TabsContent`, `Collapsible`, `CollapsibleTrigger`, `CollapsibleContent`, `Accordion`, `AccordionItem`, `AccordionTrigger`, `AccordionContent`, `TreeView`, `TreeItem`, `Table`, `TableHeader`, `TableBody`, `TableFooter`, `TableRow`, `TableHead`, `TableCell`, `TableCaption`, `DataTable`, `CommandPalette`, `CommandPaletteProvider`, `useCommandPalette`, `scoreCommandMatch`                                                                                             |
| Overlays            | `Dialog`, `DialogTrigger`, `DialogContent`, `DialogHeader`, `DialogTitle`, `DialogDescription`, `DialogFooter`, `DialogClose`, `DialogDismiss`, `AlertDialog`, `AlertDialogTrigger`, `AlertDialogContent`, `AlertDialogHeader`, `AlertDialogMedia`, `AlertDialogTitle`, `AlertDialogDescription`, `AlertDialogFooter`, `AlertDialogAction`, `AlertDialogCancel`, `Popover`, `PopoverTrigger`, `PopoverContent`, `PopoverHeader`, `PopoverTitle`, `PopoverDescription`, `PopoverClose`, `Popper`, `solvePopper`, `Tooltip`, `TooltipProvider`, `TooltipTrigger`, `TooltipContent`, `TooltipArrow`, `HoverCard`, `HoverCardTrigger`, `HoverCardContent` |
| Menus               | `DropdownMenu`, `DropdownMenuTrigger`, `DropdownMenuContent`, `MenuContent`, `MenuTypeahead`, `MenuItem`, `MenuCheckboxItem`, `MenuRadioGroup`, `MenuRadioItem`, `MenuLabel`, `MenuGroup`, `MenuSeparator`, `MenuShortcut`, `MenuSub`, `MenuSubTrigger`, `MenuSubContent`, `headingToward`, `ContextMenu`, `ContextMenuTrigger`, `ContextMenuContent`, `useContextMenuPlace`, `Menubar`, `MenubarMenu`, `MenubarTrigger`, `MenubarContent`, `MenubarArrows`, `MenubarItem`, `MenubarCheckboxItem`, `MenubarRadioGroup`, `MenubarRadioItem`, `MenubarLabel`, `MenubarSeparator`, `MenubarShortcut`, `MenubarGroup`                                     |

### Headless primitives (`@hewel/zgui/primitives`)

Headless primitives carry zero built-in stylesheets and do not depend on `Portal` or `Popper`, so they work identically inside `WindowSurface`, `LayerSurface`, and `PopupSurface`. New primitives follow a Rule of Two: extract a primitive only when at least two distinct styled consumers need the exact behavior core.

- **Overlay, presence, focus, and delay.** `createPresence`, `createRetainedPresence`, `createOverlayState`, `createDismissLayer`, `createRovingFocus`, `createVirtualFocus`, `groupOrientation`, and `createDelayed`.
- **Selection.** `createSelectionModel` (key selection, toggle, Shift range, select all, Escape) and `createMarqueeSelection` (single-pointer capture, edge auto-scroll, content-space `rect()`, virtual item geometry resolution).
- **Controls.** `RadioGroupPrimitive`, `RadioItemPrimitive`, and `SliderPrimitive` (pointer capture, independent `pointerStep`, keyboard stepping, AccessKit write-back).
- **Menus.** `MenuRootPrimitive`, `MenuListPrimitive`, `MenuItemPrimitive`, `MenuCheckboxItemPrimitive`, `MenuRadioGroupPrimitive`, `MenuRadioItemPrimitive`, `MenuSubPrimitive`, `MenuSubTriggerPrimitive`, `MenuSubContentPrimitive`, and `headingToward`. They expose `data-state`, `data-highlighted`, and `data-disabled` hooks, wire ARIA relations within one native document, omit cross-document node links, and fall back to a 180 ms leave grace timer across distinct `PopupSurface` documents.
