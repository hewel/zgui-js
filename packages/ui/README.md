# `@hewel/zgui`

Native TSX UI SDK, Solid 2.0 universal renderer, styled components, headless primitives, router, icons, and Oxlint presets for `zgui-js`.

## Install

Create a new app with the project scaffolder:

```sh
bun create zgui-js my-app
```

Or add `@hewel/zgui` to an existing Bun project:

```sh
bun add @hewel/zgui solid-js
bun add -d @hewel/zgui-cli
```

Extend `@hewel/zgui/tsconfig.native.json` in `tsconfig.json` and set `jsxImportSource` to `@hewel/zgui`. The compiled ES2022 `.js` and `.d.ts` files support `strict`, `noUncheckedIndexedAccess`, `exactOptionalPropertyTypes`, and `skipLibCheck: false` under both `tsrs` and `tsc` without browser or Node globals.

## Minimal example

```tsx
import { createSignal, renderApp, type NativeNode } from "@hewel/zgui";
import { Button, ThemeProvider } from "@hewel/zgui/components";

export const hostApiVersion = 1;

export function mount(root: NativeNode) {
  return renderApp(() => {
    const [count, setCount] = createSignal(0);
    return (
      <ThemeProvider scheme="system">
        <column>
          <text>{`Count: ${count()}`}</text>
          <Button onClick={() => setCount(value => value + 1)}>Increment</Button>
        </column>
      </ThemeProvider>
    );
  }, root);
}
```

## Subpath exports

| Entry point                      | Contents                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                  |
| -------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `@hewel/zgui`                    | Mounting (`renderApp`, `renderShell`), Solid 2.0 reactivity, twelve intrinsic elements (`<box>`, `<row>`, `<column>`, `<stack>`, `<text>`, `<label>`, `<scroll>`, `<control>`, `<field>`, `<editor>`, `<image>`, `<vector>`), core controls (`Button`, `TextField`, `TextArea`, `Image`, `Portal`, `VirtualList`, `VirtualSection`, `VirtualGrid`), node queries, selection, canvas (`createCanvasScene`, `createCanvasBuffer`), `setTransformOverride`, `createSpring`, timers, DnD, window controls, and shell surfaces |
| `@hewel/zgui/canvas-buffer`      | Worker-safe `createCanvasBuffer` builder for packed `ZCV1` binary canvas scene commands                                                                                                                                                                                                                                                                                                                                                                                                                                   |
| `@hewel/zgui/components`         | Styled native components with statically hoisted `components.css` rules and `ThemeProvider` tokens                                                                                                                                                                                                                                                                                                                                                                                                                        |
| `@hewel/zgui/primitives`         | Zero-stylesheet behavioral primitives (`createPresence`, `createRetainedPresence`, `createOverlayState`, `createDismissLayer`, `createRovingFocus`, `createVirtualFocus`, `createSelectionModel`, `createMarqueeSelection`, `RadioGroupPrimitive`, `SliderPrimitive`, `Menu*Primitive`) usable inside `WindowSurface`, `LayerSurface`, and `PopupSurface`                                                                                                                                                                 |
| `@hewel/zgui/router`             | Typed multi-instance memory router (`createRouter`, `RouterProvider`, `Outlet`, `Link`, `useNavigate`, `useParams`, `useSearchParams`, `useBeforeLeave`, `bindControlNavigation`)                                                                                                                                                                                                                                                                                                                                         |
| `@hewel/zgui/icons`              | Vector icon data for `<Icon>`                                                                                                                                                                                                                                                                                                                                                                                                                                                                                             |
| `@hewel/zgui/shell-host`         | Base-shell privileged exports (`SessionLockSurface`, `requestSessionLock`, extension overlay loading, session handoff)                                                                                                                                                                                                                                                                                                                                                                                                    |
| `@hewel/zgui/oxlint/recommended` | Solid 2.0 reactivity rules, zero-DOM guards, and memory guardrails                                                                                                                                                                                                                                                                                                                                                                                                                                                        |
| `@hewel/zgui/oxlint/strict`      | Extends `recommended` with `zgui/prefer-stylesheet`                                                                                                                                                                                                                                                                                                                                                                                                                                                                       |

## Key contracts

- **Native text controls.** `TextField` (`<field>`) and `TextArea` (`<editor>`) reject JSX children. Selection indices in `NativeValueEvent.selection`, `getSelection`, `setSelection`, and `selectAll` use JavaScript UTF-16 code-unit offsets. Setting `secure` masks painted and accessibility text and blocks offscreen capture.
- **Styling.** Put static rules, tokens, and discrete `[data-*]` or pseudo-class states in `src/app.css` and `*.module.css`, then join classes with `cx(...)` onto `class`. `className` is unsupported. Every `style` write replaces the entire `StyleOwner::Application` inline block atomically after validation. Finite numbers are accepted only for `--*` variables and `opacity`, `flex`, `flex-grow`, `flex-shrink`, `font-weight`, `line-height`, `z-index`, `order`, `animation-iteration-count`, and `scale` (plus camelCase aliases). All lengths, angles, `translate`, and `rotate` require CSS strings.
- **Wayland shell surfaces.** `LayerSurface` and `PopupSurface` require `zgui.capabilities.shellSurfaces: true`. `SessionLockSurface` requires `zgui.capabilities.sessionLock: true` in the base `package.json`. `WindowSurface` requires no shell capability. `WindowSurface`, `LayerSurface`, and `PopupSurface` accept declarative `blurRegion`. `PopupSurface` accepts `geometryInsets`, and `LayerSurface` accepts `namespace`.
- **Specifications.** Read [UI and styling specification](https://github.com/hewel/zgui-js/blob/main/docs/specs/ui-and-styling.md) and [Shell surfaces and host services specification](https://github.com/hewel/zgui-js/blob/main/docs/specs/shell-and-services.md) for complete contracts.

## License

Apache-2.0. See `LICENSE`, `NOTICE`, and `THIRD_PARTY_NOTICES.md`.
