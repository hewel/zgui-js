// Copyright 2024 the Parley Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT
//
// Upstream `src/tests/` white-box assertions inspect `LayoutContext.info` directly (which Graft 5's
// fused build intentionally bypasses) and depend on unpublished `parley_dev` workspace assets.
// Observable layout, glyph, cluster, and boundary parity is enforced end-to-end by
// `tests/parley_twin.rs`, `tests/breaks.rs`, and `tests/newline_mark.rs`.

