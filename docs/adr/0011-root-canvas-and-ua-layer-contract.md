# Root canvas and UA layer contract

**Status:** accepted

Live and Preview provide an edge-to-edge document canvas instead of imposing the counter demo's padding, font size, and background on every application. Host defaults live in the author-origin layer order `zgui.ua`, `zgui.tokens`, `zgui.components`, so application styles can override them. Application canvases consume the theme's background and foreground tokens; transparent shell surfaces keep their backdrop separate from the tokens inherited by their children. Preview uses its profile for fallback colors and scheme, and keeps the shipped font stack on an unlayered `:root` rule.

The host marks the application mount root, including after reload, instead of styling all direct `<column>` children. The mount root fills fixed-size surfaces; an auto-height popup keeps its mount root intrinsic so the runtime can measure its content. A popup that changes sizing mode updates the same mount root. Neither mode clips document overflow.

## Considered Options

- **Paint the canvas in `ThemeProvider`:** Rejected because the provider's inherited CSS is copied into transparent popup and layer documents. The provider supplies only tokens and scheme.
- **Size every `:root > column` to the viewport:** Rejected because it would also size host-owned overlays such as the dev banner, and auto-height popups would measure a viewport-sized child instead of their content.

## Consequences

- Apps own their layout and padding. The counter retains its demo styling explicitly, and the desktop scaffold opts into an edge-to-edge canvas.
- Preview comparison still checks the host root stylesheet digest; canvas changes require a fresh reviewed baseline.
