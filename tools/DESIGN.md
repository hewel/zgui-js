---
name: zgui-js
description: Hand-inked Systems Zine Sketch Plate visual system for zgui-js technical diagrams rendered natively via zgui-static-render.
colors:
  highlighter-teal: "#55d6c9"
  note-teal: "#0b6b63"
  dark-note-teal: "#5eead4"
  streak-teal: "rgba(85, 214, 201, 0.24)"
  dark-streak-teal: "rgba(85, 214, 201, 0.13)"
  highlighter-pink: "#ff85bd"
  dark-highlighter-pink: "#ff8ac0"
  note-pink: "#9f1f58"
  dark-note-pink: "#ff8ec4"
  highlighter-yellow: "#ffe84d"
  dark-highlighter-yellow: "#f5d547"
  paper-warm: "#fff8e8"
  surface-ivory: "#fffdf7"
  ink-marker: "#151412"
  ink-muted: "#3d382f"
  note-rule: "rgba(21, 20, 18, 0.10)"
  halftone-dot: "rgba(21, 20, 18, 0.28)"
  dark-paper-charcoal: "#191816"
  dark-surface-board: "#22201d"
  dark-ink-chalk: "#f4efe4"
  dark-ink-muted: "#cec7b8"
  dark-highlighter-ink: "#161513"
  dark-note-rule: "rgba(244, 239, 228, 0.10)"
  dark-halftone-dot: "rgba(244, 239, 228, 0.24)"
typography:
  display:
    fontFamily: "'Caveat Brush', 'Noto Sans'"
    fontSize: "44px"
    fontWeight: 400
    lineHeight: "46px"
    letterSpacing: "0.4px"
  headline:
    fontFamily: "'Caveat Brush', 'Noto Sans'"
    fontSize: "24px"
    fontWeight: 400
    lineHeight: "26px"
  title:
    fontFamily: "'Caveat Brush', 'Noto Sans'"
    fontSize: "19px"
    fontWeight: 400
    lineHeight: "22px"
  body:
    fontFamily: "'Open Sans', 'Noto Sans'"
    fontSize: "13.5px"
    fontWeight: 400
    lineHeight: "19px"
  label:
    fontFamily: "'Patrick Hand', 'Noto Sans'"
    fontSize: "15px"
    fontWeight: 400
    lineHeight: "18px"
  code:
    fontFamily: "'Ioskeley Mono', 'Noto Sans'"
    fontSize: "12.5px"
    fontWeight: 600
    lineHeight: "17px"
rounded:
  none: "0px"
  panel: "10px"
  full: "9999px"
spacing:
  xs: "4px"
  sm: "8px"
  md: "12px"
  lg: "18px"
  xl: "28px"
  2xl: "36px"
components:
  highlighter-callout-pink:
    backgroundColor: "{colors.highlighter-pink}"
    textColor: "{colors.ink-marker}"
    typography: "{typography.label}"
    rounded: "{rounded.none}"
    padding: "4px 12px"
  highlighter-callout-yellow:
    backgroundColor: "{colors.highlighter-yellow}"
    textColor: "{colors.ink-marker}"
    typography: "{typography.title}"
    rounded: "{rounded.none}"
    padding: "4px 14px"
  bridge-badge:
    backgroundColor: "{colors.highlighter-teal}"
    textColor: "{colors.ink-marker}"
    typography: "{typography.code}"
    rounded: "{rounded.none}"
    padding: "4px 12px"
  marker-tape:
    backgroundColor: "{colors.ink-marker}"
    textColor: "{colors.paper-warm}"
    typography: "{typography.title}"
    rounded: "{rounded.none}"
    padding: "3px 13px"
  marker-tape-dark:
    backgroundColor: "{colors.dark-ink-chalk}"
    textColor: "{colors.dark-paper-charcoal}"
    typography: "{typography.title}"
    rounded: "{rounded.none}"
    padding: "3px 13px"
  step-badge:
    backgroundColor: "{colors.highlighter-teal}"
    textColor: "{colors.ink-marker}"
    rounded: "{rounded.full}"
    size: "27px"
  panel-notebook:
    backgroundColor: "{colors.surface-ivory}"
    textColor: "{colors.ink-marker}"
    rounded: "{rounded.panel}"
    padding: "16px 18px 15px 18px"
  panel-halftone:
    backgroundColor: "{colors.surface-ivory}"
    textColor: "{colors.ink-marker}"
    rounded: "{rounded.panel}"
    padding: "16px 20px 15px 20px"
  gpu-fountainhead:
    backgroundColor: "{colors.streak-teal}"
    textColor: "{colors.ink-marker}"
    rounded: "{rounded.panel}"
    padding: "10px 13px"
  target-card:
    backgroundColor: "{colors.surface-ivory}"
    textColor: "{colors.ink-marker}"
    rounded: "{rounded.panel}"
    padding: "15px 16px"
---

# Design System: zgui-js

## Overview

**Creative North Star: "The Systems Zine Sketch Plate"**

This visual system documents `zgui-js` as a hand-inked Linux technical zine plate rendered natively through `crates/zgui-static-render` (`tools/render-arch-diagram.ts`). Grounded in the clarity and warmth of independent systems zines, it replaces SaaS bento grids, glossy gradients, and generic box-arrow flowcharts with open warm-cream paper (`#fff8e8`) or matte ink-board charcoal (`#191816`), hand-wobbled marker strokes, three felt-tip highlighter swipes, and tactile print textures.

Every visual device maps directly to an architectural boundary: build steps sit unboxed on open paper separated only by faint dashed sketch rules; a full-width dashed seam with a raw yellow highlighter swipe marks where Bun stops and the single Rust process begins; runtime zones contrast a ruled notebook sheet (`zgui-host`) against a wider halftone-backed engine plate (`Upstream zgui`) ending in a hatched GPU fountainhead; and a single forked trunk feeds illustrated live Wayland and headless preview targets. Both light and dark polarities ship as first-class GitHub `<picture>` twins with synchronized contrast discipline.

**Key Characteristics:**

- Dual warm polarities: uncoated cream paper (`#fff8e8`) paired with matte ink-board charcoal (`#191816`), keeping all neutrals in the warm `78°–91°` hue family with zero cold blue-gray cast.
- Deterministic hand-drawn SVG geometry (`hashNoise` quadratic wobble) measured in a two-pass layout-then-overlay pipeline so every frame, underline, and curved arrow snaps to exact Parley/Taffy text bounds.
- Three raw multi-stroke felt-tip highlighters (teal, pink, yellow) strictly separated from deeper WCAG AA margin-annotation inks so no pastel text ever touches paper.
- Four-tier tactile print materiality — Open Paper, `NOTE PAPER` ruled lines, `ZINE DOT` halftone stipple, and `MARKER STREAK` diagonal hatching — with zero CSS `box-shadow`, gradients, or blur.
- Four-voice typographic hierarchy separating expressive brush headings (`Caveat Brush`), margin hand notes (`Patrick Hand`), clean technical prose (`Open Sans`), and strict monospace code tokens (`Ioskeley Mono`).

## Colors

Warm archival paper and charcoal ink grounds anchor three high-chroma felt-tip highlighters, each paired with high-contrast margin inks tuned independently for light and dark GitHub viewing.

### Primary

- **Highlighter Teal** (`#55d6c9`): Structural technical accent shared identically across light and dark polarities. Fills the raw multi-stroke `ui-bridge` badge swipe, masthead waving brush underline, `Upstream zgui` title underline (`3.2px`), circular Build step badges (`1`/`2`/`3`), the sealed-crate checkmark seal, and the headless preview capture bar (`0.45` opacity).
- **Note Teal** (`#0b6b63`) / **Dark Note Teal** (`#5eead4`): WCAG AA foreground teal for colored arrows and annotations (`native ops & styles`, top `ui-bridge` arrow, right GPU fork branch, `exact same GPU path, headless!`, and headless viewfinder crops).
- **Streak Teal** (`rgba(85, 214, 201, 0.24)`) / **Dark Streak Teal** (`rgba(85, 214, 201, 0.13)`): Translucent diagonal `MARKER STREAK` hatching inside the `wgpu + Vello GPU Pipeline` convergence zone; dialed down in dark mode so chalk prose stays effortless to read.

### Secondary

- **Highlighter Pink** (`#ff85bd`) / **Dark Highlighter Pink** (`#ff8ac0`): Contrast and boundary-assertion accent. Drives the multi-stroke headline highlight behind `ACTUALLY WORKS!`, the top-right `NO WEBVIEW · NO BROWSER DOM!` swipe, `zgui-host` title underline (`3.2px`), host bullet dots, and the Wayland `PopupSurface` vignette fill (`0.28` opacity).
- **Note Pink** (`#9f1f58`) / **Dark Note Pink** (`#ff8ec4`): WCAG AA foreground magenta-rose for negative invariants and live-target callouts (`No window, document, fetch, or process globals!`, headline starburst, left GPU fork branch, `for live apps & desktop shells`, and vignette sealing marks).

### Tertiary

- **Highlighter Yellow** (`#ffe84d`) / **Dark Highlighter Yellow** (`#f5d547`): Reserved exclusively for the process-cut boundary swipe (`BUN STOPS HERE — SINGLE RUST PROCESS TAKES OVER!`) and translucent vignette highlights (sealed crate at `0.32`, Wayland `LayerSurface` top bar at `0.50`, and headless `result.json` stamp at `0.60`).

### Neutral

- **Warm Paper** (`#fff8e8`) / **Dark Paper Charcoal** (`#191816`): Root `.canvas` ground and inverted knockout text (`tapeInk`) inside the marker-tape phase header.
- **Ivory Surface** (`#fffdf7`) / **Dark Surface Board** (`#22201d`): Subtle tonal lift inside framed runtime panels, target cards, and vignette window chrome.
- **Marker Ink** (`#151412`) / **Dark Chalk Ink** (`#f4efe4`): Primary stroke, display heading, code token, arrow, and marker-tape background (`tapeBg`) ink.
- **Dark Highlighter Ink** (`#161513`): Near-black ink forced onto text sitting over luminous yellow, pink, and teal highlighter swipes in dark mode (light mode reuses `#151412`).
- **Muted Ink** (`#3d382f`) / **Dark Muted Ink** (`#cec7b8`): Body prose, baseline panel sub-tags (`owner UI thread`, `Rust native engine`), footer metadata, and secondary vignette wireframes.
- **Note Rule** (`rgba(21, 20, 18, 0.10)`) / **Dark Note Rule** (`rgba(244, 239, 228, 0.10)`): Low-contrast ink hairlines for `NOTE PAPER` horizontal rules, open-paper Build step dividers, and internal `Upstream zgui` stage separators.
- **Halftone Dot** (`rgba(21, 20, 18, 0.28)`) / **Dark Halftone Dot** (`rgba(244, 239, 228, 0.24)`): Stipple dot tone for `ZINE DOT` exterior shadows.

### Named Rules

**The Raw Highlighter Ink Rule.** Text painted over yellow, pink, or teal highlighter swipes always renders in near-black ink (`#151412` light / `#161513` dark), never white or chalk, in both polarities.

**The Dual-Ink AA Margin Rule.** Bright felt-tip highlighter colors (`#ffe84d`, `#ff85bd`, `#55d6c9`) are fills and thick underlines only; colored text and directional arrows on paper must step down to `note-teal` / `note-pink` in light mode and step up to `dark-note-teal` / `dark-note-pink` in dark mode.

**The Inverted Tape Rule.** Phase header strips invert the canvas polarity directly (`ink-marker` fill with `paper-warm` ink in light mode; `dark-ink-chalk` fill with `dark-paper-charcoal` ink in dark mode) rather than introducing a fourth accent hue.

## Typography

**Display Font:** `Caveat Brush` (fallback `Noto Sans`; bundled SIL OFL TTF at `tools/arch-fonts/CaveatBrush-Regular.ttf`)
**Annotation Font:** `Patrick Hand` (fallback `Noto Sans`; bundled SIL OFL TTF at `tools/arch-fonts/PatrickHand-Regular.ttf`)
**Body Font:** `Open Sans` (fallback `Noto Sans`; resolves to bundled `Noto Sans` in `--hermetic` mode)
**Label/Mono Font:** `Ioskeley Mono` (fallback `Noto Sans`; resolves to bundled `Noto Sans` in `--hermetic` mode)

**Character:** Expressive hand-brushed display lettering gives technical boundaries human editorial punch while `Open Sans` and `Ioskeley Mono` keep dense runtime specifications crisp and scannable at README width (`~896px`). Note that the shipped plate lands body copy at `13.5px` (tighter than the initial `14px` draft target) to preserve balanced line wraps inside asymmetric runtime columns.

### Hierarchy

- **Display** (`400`, `44px`, `46px` line-height, `0.4px` tracking, `Caveat Brush`): Single masthead plate title (`HOW ZGUI-JS ACTUALLY WORKS!`).
- **Headline** (`400`, `24px`, `26px` line-height, `Caveat Brush`): Primary runtime panel headings (`zgui-host`, `Upstream zgui`); Build step titles and Target card titles step down slightly to `22px` (`24px` line-height).
- **Title** (`400`, `19px`, `22px` line-height, `Caveat Brush`): Subsection items (`Embedded QuickJS-NG + Solid 2.0`, `Native UI Tree`, `wgpu + Vello GPU Pipeline`) and the process-cut banner (`0.4px` tracking); marker-tape phase headers sit at `17px` with wider `0.9px` tracking.
- **Body** (`400`, `13.5px`, `19px` line-height, `Open Sans`): Concise 1–2 line technical explanations in `ink-muted` (`#3d382f` / `#cec7b8`), promoted to full `ink-marker` / `dark-ink-chalk` inside the hatched GPU fountainhead strip.
- **Label** (`400`, `15px`, `18px` line-height, `Patrick Hand`): Margin notes (`native ops & styles`, `events & layout`) and negative callouts (`No window, document, fetch, or process globals!`); scales contextually to `16.5px` (`0.5px` tracking) on the top-right callout swipe, `15.5px` on GPU fork notes, `14px` on baseline panel sub-tags, and `13.5px` in the plate footer.
- **Code** (`600`, `12.5px`, `17px` line-height, `Ioskeley Mono`): Package, crate, CLI, and surface tokens (`Solid 2.0 · *.module.css · assets/`, `Window · Layer · Popup · Lock`); steps to `12px` (`600`) under host bullets and `15px` (`700`) on the `ui-bridge` center badge.

### Named Rules

**The Four-Voice Separation Rule.** Every typographic family owns an exclusive semantic domain: `Caveat Brush` for structural headings and banners, `Patrick Hand` for editorial annotations and sub-tags, `Open Sans` for explanatory prose, and `Ioskeley Mono` strictly for code, crate, file, and CLI identifiers.

**The Grayscale Raster Rule.** All plate text rasterizes with `textAa: "grayscale"` at `2x` scale (`2080px` wide) via `zgui-static-render` so thin brush strokes and monospace glyphs scale cleanly down into GitHub's `~896px` README column without subpixel fringing.

## Layout

The diagram is a single vertical narrative plate fixed at `1040px` logical width (`2080px` at `2x` Retina scale) with `28px 34px 24px 34px` interior page margins inside a `10px`-inset outer hand-inked border. Sections flow top-to-bottom at an `18px` vertical rhythm across five clear architectural bands:

1. **Masthead**: Single horizontal row (`padding-bottom: 10px`) anchoring the left `44px` display headline (`10px` baseline gap between plain and highlighted spans) opposite the right-aligned pink callout swipe (`margin-right: 16px`).
2. **Open-Paper Build Strip**: `12px` below the marker-tape phase strip, three unboxed columns span the full width with generous `36px` gutters (`flex: 1`, `flex: 1`, `flex: 1.15` for the Sealed Package + isometric vignette) so curved build arrows breathe cleanly between steps.
3. **Process-Cut Seam**: `62px`-tall band (`padding-left: 48px`) bisected edge-to-edge (`x: 34` to `w - 34`) by a hand-wobbled dashed ink rule (`stroke-dasharray: 7 6`) interrupted only by the yellow highlighter banner.
4. **Asymmetric Runtime Trio**: Zero-gap three-column row balancing `zgui-host` (`flex: 0.86`, `16px 18px 15px 18px` padding), the fixed `152px` `ui-bridge` channel (`padding: 0 8px`, `gap: 28px`), and the wider `Upstream zgui` engine plate (`flex: 1.18`, `16px 20px 15px 20px` padding) containing a two-column top split (`16px` gap), middle horizontal layout row (`8px 0` padding), and bottom hatched GPU strip (`10px 13px` padding).
5. **Shared GPU Fork & Target Pair**: A `56px`-tall relative fork band hosts the descending single trunk, ink junction dot, dual curved branches, and measured annotations above two horizontal target cards (`28px` gap; `flex: 1.06` live vs `flex: 0.96` preview; `15px 16px` padding), closing on a `12px` top-padded license/engine colophon.

### Named Rules

**The Two-Pass Measure Rule.** Background textures (`z-index: 0`) and foreground connectors (`z-index: 2`) are never hand-tuned to hardcoded pixel estimates; Pass 1 computes Taffy/Parley `borderBox` metrics at `1040 × 1600`, `buildOverlay()` derives every SVG path from those rects, and Pass 2 rasters the finalized height.

**The Static-Render Purity Rule.** Layouts rely solely on the `zgui-static-render` CSS subset and inline SVG `<vector>` layers — zero CSS `url()`, `@import`, `@font-face`, or `<image>` elements inside SVG.

## Elevation & Depth

This system uses **zero CSS `box-shadow`, zero gradients, and zero blur filters**. Depth and structural hierarchy are built entirely from paper-to-surface tonal contrast (`#fff8e8` → `#fffdf7` light; `#191816` → `#22201d` dark) plus four native Vello SVG print-materiality layers:

- **Open Paper** (`paper-warm` / `dark-paper-charcoal`, flat): Narrative open space for the masthead, Build steps, process cut, bridge channel, and fork band.
- **`NOTE PAPER` Ruled Sheet** (`notebookRules`, flat): Subtle `1px` hand-wobbled horizontal ink rules (`note-rule`, `22px` vertical pitch, `0.5px` wobble) starting `16px` below the `zgui-host` heading, differentiating the JS/host sandbox sheet without adding exterior shadow weight.
- **`ZINE DOT` Halftone Stipple** (`halftoneShadow`, lifted): Two-row/two-column staggered dot pattern (`7px` pitch, inner radius `1.55px` stepping out to `1.05px`, `halftone-dot` color) hugging the right and bottom outer edges of `Upstream zgui` and `Live Desktop & Wayland Shell` (clipped `-8px` vertically on the live card so dots clear the footer).
- **`MARKER STREAK` Diagonal Hatching** (`markerStreakFill`, inset focal zone): `45°` round-capped marker lines (`3.4px` width, `12px` pitch, `streak-teal`) inset `6px` strictly inside the `wgpu + Vello GPU Pipeline` sub-frame so caps never bleed over borders.

### Named Rules

**The Selective Halftone Rule.** Reserve `ZINE DOT` halftone stipple for structural anchor plates (`Upstream zgui` and `Live Desktop & Wayland Shell`); leave `zgui-host` and `Headless Offscreen Preview` flat so paired zones carry asymmetric visual weight.

**The Strict Inset Hatch Rule.** Diagonal `MARKER STREAK` strokes must stay inset at least `6px` inside their enclosing hand-wobbled frame so round stroke caps never clip or protrude beyond the ink outline.

## Shapes

Every outline is drawn as a continuous, single-path hand-wobbled vector generated deterministically from `hashNoise(seed)` so repeated renders produce bit-for-bit identical organic geometry while avoiding mechanical straight lines.

- **Wobbled Panel Frames (`sketchFrame`)**: Continuous rounded rectangle (`10px` radius, clamped to `min(10, w/4, h/4)`) with quadratic Bezier edge jitter (`stroke-linecap="round"`, `stroke-linejoin="round"`). Stroke weight and wobble scale hierarchically (refining the brief's `2.2px` baseline into four deliberate weights):
  - Outer zine plate frame: `2.9px` stroke, `1.8px` wobble amplitude
  - Primary runtime panels (`zgui-host`, `Upstream zgui`): `2.3px` stroke, `1.25px`–`1.35px` wobble
  - Target cards (`Live Desktop`, `Headless Preview`): `2.2px` stroke, `1.2px` wobble
  - Inner GPU fountainhead frame: `1.7px` stroke, `0.9px` wobble
- **Raw Multi-Stroke Highlighters (`organicHighlighter`)**: Zero bounding rectangle (`0px` radius). Three stacked translucent chisel-tip bands (`0.96`, `0.92`, `0.78` fill opacity) with uneven left/right overhangs (`-4px` to `+5px`) and `2.2px` midpoint jitter.
- **Brushed Marker Tape (`markerTapeStrip`)**: Single opaque skewed polygon with subtle `1.5px` top/bottom wave, zero outline stroke.
- **Organic Circles & Vignettes**: Step badges (`27 × 27px`, `2px` ink rim) and bullet dots (`11 × 11px`, `1.3px` ink rim) use slightly irregular cubic loops rather than geometric `<circle>` primitives; architectural vignettes (`58 × 48px` sealed crate, `96 × 68px` Wayland desktop, `94 × 68px` headless capture) pair `1.6px`–`2.2px` rounded ink linework with `0.28`–`0.60` translucent highlighter washes.
- **Directional Arrows (`sketchQuadArrow`, `sketchCubicArrow`)**: Curved `2.3px`–`2.6px` strokes with open `V` arrowheads (`10.5px`–`11px` barbs at `±2.58 rad`) aligned to the incoming curve chord (`t = 0.88` on cubic curves) so arrowheads sit symmetrically on steep arcs; trunk forks terminate in a solid `4.2px`-radius ink junction dot.

## Components

### Highlighter Callout Swipes

Unboxed felt-tip emphasis bars carrying headline punches, process boundaries, and the central bridge token directly on open paper.

- **Shape:** Raw multi-stroke chisel-ended swipe (`0px` radius, no ink outline) generated by `organicHighlighter` behind the measured text box.
- **Variants:** Pink assertion swipe (`NO WEBVIEW · NO BROWSER DOM!`, `4px 12px` padding, `Patrick Hand 16.5px`, paired with three `1.9px` radial ink accent rays on the right); yellow process-cut banner (`BUN STOPS HERE — SINGLE RUST PROCESS TAKES OVER!`, `4px 14px` padding, `Caveat Brush 19px`, flanked by dashed seam lines and two `1.8px` left emphasis ticks); teal `ui-bridge` badge (`4px 12px` padding, `Ioskeley Mono 15px 700`).
- **Color Assignment:** `highlighter-pink` / `highlighter-yellow` / `highlighter-teal` fill with forced dark ink (`#151412` light / `#161513` dark).

### Marker-Tape Phase Label

High-contrast hand-brushed chapter tape marking major timeline phases without adding a box border.

- **Shape:** Single skewed hand-brushed strip (`0px` radius, `3px 13px` padding) via `markerTapeStrip`.
- **Color Assignment:** `ink-marker` fill with `paper-warm` text in light mode; inverted to `dark-ink-chalk` fill with `dark-paper-charcoal` text in dark mode.
- **Typography:** `Caveat Brush` (`17px`, `400`, `0.9px` letter-spacing), self-aligned flush left.

### Hand-Circled Step Badge

Numbered open-paper step markers driving horizontal scan across the Build strip.

- **Shape:** `27 × 27px` hand-drawn organic circle (`full` silhouette) with `2px` `ink-marker` / `dark-ink-chalk` stroke and `2.3px` hand-drawn numeral paths.
- **Color Assignment:** `highlighter-teal` fill with dark `#151412` numeral stroke, paired horizontally (`9px` gap) with a `22px` `Caveat Brush` title and open-paper code/body stack below.

### Ruled Notebook Panel (`NOTE PAPER`)

Sandboxed runtime container (`zgui-host`) styled as a lined technical notebook page.

- **Corner Style:** Hand-wobbled `10px` radius (`2.3px` ink outline, `1.25px` wobble).
- **Background & Texture:** `surface-ivory` / `dark-surface-board` fill overlaid with `1px` horizontal `note-rule` lines (`22px` pitch starting `16px` below the heading).
- **Shadow Strategy:** Flat (no halftone stipple).
- **Internal Structure:** `16px 18px 15px 18px` padding, `11px` gap; `24px` title with a layout-measured `3.2px` `highlighter-pink` underline and right-aligned `14px` `Patrick Hand` sub-tag; `11px` pink-filled bullet dots indenting code/body copy by `19px`; `note-pink` invariant callout anchored to the bottom (`margin-top: auto`).

### Halftone Engine Panel (`ZINE DOT` + `MARKER STREAK`)

Wider structural container (`Upstream zgui`) housing layered native Rust subsystems and the shared GPU fountainhead.

- **Corner Style:** Hand-wobbled `10px` radius (`2.3px` ink outline, `1.35px` wobble).
- **Background & Texture:** `surface-ivory` / `dark-surface-board` fill with `1.5px` hand-sketched internal stage rules (`note-rule`) and a nested `10px`-radius GPU fountainhead (`10px 13px` padding, `1.7px` inner outline, `MARKER STREAK` teal diagonal hatching).
- **Shadow Strategy:** Exterior `ZINE DOT` halftone stipple (`halftone-dot`, `7px` pitch) along full right and bottom edges.
- **Internal Padding:** `16px 20px 15px 20px`, `11px` gap; `24px` title underlined in `3.2px` `highlighter-teal`.

### Illustrated Target Cards

Bottom-band dual output cards pairing miniature architectural ink sketches with concise runtime specifications.

- **Corner Style:** Hand-wobbled `10px` radius (`2.2px` ink outline, `1.2px` wobble).
- **Background & Shadow:** `surface-ivory` / `dark-surface-board` fill; `Live Desktop & Wayland Shell` carries right/bottom `ZINE DOT` stipple trimmed `8px` above the footer, while `Headless Offscreen Preview` remains flat.
- **Internal Structure:** Horizontal row (`15px 16px` padding, `14px`–`15px` gap) pairing a hand-drawn SVG vignette (`96 × 68px` multi-surface Wayland stack or `94 × 68px` offscreen capture + sealed `result.json` stamp) with `22px` title, `12.5px` mono spec line, and `13.5px` body copy.

### Hand-Inked Connectors & Margin Annotations

Expressive curved arrows and floating hand-lettered notes showing data, control, and GPU flow across boundaries.

- **Arrows:** Curved `2.3px`–`2.6px` quadratic and cubic paths (`ink`, `note-teal`, or `note-pink`) rendered on `z-index: 2` with tangent-aligned open arrowheads; bidirectional `ui-bridge` arcs frame the teal badge cleanly (`±14px` vertical offset), and the shared GPU trunk drops into a `4.2px`-radius ink dot before forking left (`note-pink`) and right (`note-teal`).
- **Annotations:** `Patrick Hand` (`15px`–`15.5px`, `18px` line-height) in `note-teal`, `note-pink`, or `ink`, positioned from Pass 1 layout coordinates so labels never collide with strokes.

## Do's and Don'ts

### Do:

- **Do** compute every frame, underline, halftone shadow, and curved arrow from Pass 1 `borderBox` metrics so hand-drawn geometry stays locked to live text bounds across both themes.
- **Do** keep text atop yellow, pink, and teal highlighter swipes in near-black ink (`#151412` light / `#161513` dark) in both light and dark polarities.
- **Do** use `note-teal` (`#0b6b63` / `#5eead4`) and `note-pink` (`#9f1f58` / `#ff8ec4`) for colored margin annotations and directional arrows to maintain WCAG AA contrast on warm paper and dark charcoal.
- **Do** preserve deterministic `hashNoise(seed)` paths and `2x` grayscale rasterization (`1040px` logical → `2080px` PNG) so diagrams stay crisp and reproducible inside `crates/zgui-static-render`.
- **Do** separate semantic text roles across the four-voice pairing (`Caveat Brush` headings, `Patrick Hand` margin notes, `Open Sans` prose, `Ioskeley Mono` code tokens).
- **Do** differentiate paired containers through tactile print textures (`NOTE PAPER` rules vs `ZINE DOT` halftone vs `MARKER STREAK` hatching) rather than uniform card chrome.

### Don't:

- **Don't** wrap raw highlighter callouts, bridge badges, or open-paper Build steps in closed rectangular borders; reserve `sketchFrame` containers for runtime execution zones and output targets.
- **Don't** use CSS `box-shadow`, gradients, blur filters, or solid offset drop shadows; express elevation exclusively through `ZINE DOT` halftone stipple (`7px` pitch) and subtle paper-to-surface warmth shifts.
- **Don't** render pastel highlighter colors (`#ffe84d`, `#ff85bd`, `#55d6c9`) directly as foreground text on `#fff8e8` cream paper.
- **Don't** apply `ZINE DOT` halftone stipple uniformly to every box; keep `zgui-host` and `Headless Offscreen Preview` flat so the visual weight hierarchy holds.
- **Don't** introduce CSS `url()`, `@import`, `@font-face`, or `<image>` tags inside SVG, which violate `zgui-static-render`'s self-contained rendering pipeline.
- **Don't** mix `Ioskeley Mono` into prose descriptions or set technical package/file paths in `Caveat Brush`.
