import { runBounded } from "./run-bounded.mjs";

const SUITES = [
  {
    crate: "ibex",
    args: ["--workspace", "--lib", "--exclude", "ibex-compile"],
  },
  {
    // The full compiler suite needs upstream benchmark fixtures and JS/runtime oracles.
    crate: "ibex",
    args: ["-p", "ibex-compile", "--lib"],
    filters: [
      "const_prop_tests::",
      "dts::",
      "limits::",
      "modules::",
      "sourcemap::",
      "spill_tests::",
      "ir_operands_covers_every_opcode",
      "basic_block_liveness",
      "syntax_and_unsupported_constructs",
      "literals_closures_calls_and_exceptions",
      "typescript_annotations_are_erased",
      "literal_templates_only_patch_dynamic_slots",
      "registers_are_recycled",
      "large_string_tables",
    ],
  },
  {
    crate: "ibex",
    args: ["-p", "ibex-vm", "--features", "intl,shared-memory", "--lib"],
  },
  {
    crate: "ibex",
    args: ["-p", "ibex-heap", "--features", "shared-memory", "--lib"],
  },
  {
    crate: "zgui-runtime",
    args: [
      "--test",
      "controlled",
      "--test",
      "value",
      "--test",
      "editing",
      "--test",
      "caret",
      "--test",
      "caret_reveal",
      "--test",
      "cursor",
      "--test",
      "popup_auto_height",
      "--test",
      "geometry_observation",
      "--test",
      "observe_owed",
      "--test",
      "observed_place",
      "--test",
      "scale",
      "--test",
      "damage",
      "--test",
      "drag_over",
      "--test",
      "shared_text",
      "--test",
      "anim_lifecycle",
      "--test",
      "scroll_root",
      "--test",
      "scroll_touchpad",
      "--test",
      "scroll_owed",
      "--test",
      "overlay_scrollbar",
      "--test",
      "scrollbar",
      "--test",
      "scroll_hit",
      "--test",
      "scroll_arrival",
      "--test",
      "style_revisions",
      "--test",
      "image_policy",
      "--test",
      "images_end_to_end",
      "--test",
      "held_frame",
      "--test",
      "frame_callback",
      "--test",
      "frame_report",
      "--test",
      "focus_trap",
      "--test",
      "inert",
      "--test",
      "session_lock",
      "--test",
      "shell_lifecycle",
      "--test",
      "window_state",
      "--test",
      "parent_window",
      "--test",
      "surface_recovery",
      "--test",
      "windowless",
      "--test",
      "document_selection",
      "--test",
      "blur_region",
      "--test",
      "layout_metrics",
      "--test",
      "a11y",
      "--test",
      "maintenance",
    ],
  },
  {
    crate: "zgui-runtime",
    args: ["--lib"],
  },
  {
    crate: "zgui-vocab",
    args: ["--lib"],
  },
  {
    crate: "zgui-scene",
    args: ["--lib"],
  },
  {
    crate: "zgui-testkit-scene",
    args: ["--lib"],
  },
  {
    crate: "zgui-atlas",
    args: ["--lib"],
  },
  {
    crate: "zgui-render",
    args: ["--lib"],
  },
  {
    crate: "zgui-platform",
    args: ["--lib"],
  },
  {
    crate: "zgui-platform-wayland",
    args: ["--lib"],
  },
  {
    crate: "zgui-platform-wayland",
    args: [
      "--test",
      "layer_protocol",
      "--test",
      "session_lock_protocol",
      "--test",
      "popup_protocol",
      "--test",
      "dnd_source_protocol",
      "--test",
      "file_drop",
      "--test",
      "background_effect_protocol",
      "--test",
      "activation_token_protocol",
    ],
  },
  {
    crate: "zgui-platform-headless",
    args: ["--lib"],
  },
  {
    crate: "zgui-platform-headless",
    args: ["--test", "session_lock"],
  },
  {
    crate: "zgui-layout",
    args: [
      "--lib",
      "--test",
      "box_tree",
      "--test",
      "fragments",
      "--test",
      "inline_cache",
      "--test",
      "parallel_replaced",
      "--test",
      "recycle",
      "--test",
      "scroll_region",
      "--test",
      "text_overflow",
      "--test",
      "wide_tree_hit_index",
    ],
  },
  {
    crate: "zgui-paint",
    args: [
      "--lib",
      "--test",
      "content",
      "--test",
      "vector",
      "--test",
      "scrollbar_style",
      "--test",
      "acceptance",
    ],
  },
  {
    crate: "zgui-scroll",
    args: ["--lib"],
  },
  {
    crate: "zgui-style",
    args: ["--lib"],
    filters: ["driver::animations"],
  },
  {
    crate: "zgui-style",
    args: ["--test", "stylex_profile", "--test", "restyle"],
  },
  {
    crate: "zgui-dom",
    args: ["--lib"],
    filters: ["mutate::edit"],
  },
  {
    crate: "zgui-dom",
    args: ["--test", "engine"],
  },
  {
    crate: "zgui-image",
    args: ["--lib"],
  },
  {
    crate: "zgui-input",
    args: ["--lib", "--test", "dispatch"],
  },
  {
    crate: "zgui-a11y",
    args: ["--lib"],
  },
  {
    crate: "zgui-text-parley",
    args: ["--lib"],
    filters: ["raster::glyphs"],
  },
  {
    crate: "zgui-text-parley",
    args: ["--lib"],
    filters: ["shape::glyphs"],
  },
  {
    crate: "zgui-text-parley",
    args: ["--lib"],
    filters: ["shape::style"],
  },
  {
    crate: "zgui-text-parley",
    args: ["--lib"],
    filters: ["system::instances"],
  },
  {
    crate: "zgui-view",
    args: ["--lib", "--test", "keyed_reconciliation", "--test", "listener_zone"],
  },
  {
    crate: "zgui-view-dom",
    args: ["--lib", "--test", "observations"],
  },
  {
    crate: "zgui",
    args: ["--lib"],
  },
  {
    crate: "zgui-render-wgpu",
    args: [
      "--lib",
      "--test",
      "device",
      "--test",
      "dmabuf_import",
      "--test",
      "plan",
      "--test",
      "filters",
    ],
  },
  {
    crate: "cephal",
    args: [
      "--lib",
      "--test",
      "incremental",
      "--test",
      "fast_paths",
      "--test",
      "measure_count",
      "--test",
      "observe",
    ],
  },
  {
    crate: "parley",
    args: ["--lib", "--test", "breaks", "--test", "newline_mark", "--test", "parley_twin"],
  },
];

const argv = process.argv.slice(2);
const fetchOnly = argv.includes("--fetch");
const filters = argv.filter(arg => arg !== "--fetch");

function selectSuites(requested) {
  if (requested.length === 0) return SUITES;
  const chosen = [];
  const seen = new Set();
  for (const filter of requested) {
    const exact = SUITES.filter(suite => suite.crate === filter);
    const matches = exact.length > 0 ? exact : SUITES.filter(suite => suite.crate.includes(filter));
    for (const suite of matches) {
      if (!seen.has(suite)) {
        seen.add(suite);
        chosen.push(suite);
      }
    }
  }
  return chosen;
}

const selected = selectSuites(filters);
if (selected.length === 0) {
  console.error(`No vendored test suites matched: ${filters.join(", ")}`);
  process.exit(1);
}

const steps = fetchOnly
  ? [...new Set(selected.map(suite => suite.crate))].map(crate => ({
      phase: "build",
      args: ["fetch", "--manifest-path", `vendor/${crate}/Cargo.toml`],
    }))
  : (() => {
      const planned = [];
      const compiledKeys = new Set();
      for (const suite of selected) {
        const cargoArgs = [
          "test",
          "-j",
          "4",
          "--manifest-path",
          `vendor/${suite.crate}/Cargo.toml`,
          ...suite.args,
          "--offline",
        ];
        const compileKey = cargoArgs.join(" ");
        if (!compiledKeys.has(compileKey)) {
          compiledKeys.add(compileKey);
          planned.push({ phase: "build", args: [...cargoArgs, "--no-run"] });
        }
        planned.push({
          phase: "test",
          args: suite.filters ? [...cargoArgs, "--", ...suite.filters] : cargoArgs,
        });
      }
      return planned;
    })();

// Hermetic Wayland protocol suites run against private sockets and must not attach to a live
// host desktop portal over DBUS_SESSION_BUS_ADDRESS (which emits async appearance wakes).
const testEnv = { ...process.env, DBUS_SESSION_BUS_ADDRESS: "" };

for (const step of steps) {
  console.log(`\n==> cargo ${step.args.join(" ")}`);
  const status = await runBounded("cargo", step.args, {
    phase: step.phase,
    ...(step.phase === "test" ? { env: testEnv } : {}),
  });
  if (status !== 0) {
    process.exitCode = status;
    break;
  }
}
