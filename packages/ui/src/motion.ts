import { createMemo, omit, untrack, useContext } from "#solid";
import { exclusiveSlot, provide } from "./components/shared.js";
import { bridgeFor } from "./host.js";
import {
  LayoutGroupContext,
  MotionPolicyContext,
  bindLayoutProjection,
  type ProjectionSpring,
  type TransitionEffect,
} from "./layout-projection.js";
import { createElement, spread } from "./renderer/index.js";
import type { SpringNumberOption, SpringPhysicsOptions } from "./spring.js";
import type { NativeChild, NativeElementProps, NativeNode } from "./types.js";

export interface MotionConfigProps {
  /** Overrides inherited layout spring parameters by name. */
  readonly spring?: Pick<SpringPhysicsOptions, keyof ProjectionSpring> | undefined;
  /** Overrides inherited reduced motion; absent follows the session (normally the desktop preference). */
  readonly reducedMotion?: boolean | undefined;
  readonly children?: NativeChild;
}

function readNumber(value: SpringNumberOption | undefined): number | undefined {
  return typeof value === "function" ? value() : value;
}

/** Supplies motion policy to participating descendants without adding a layout box. */
export function MotionConfig(props: MotionConfigProps): NativeChild {
  const parent = useContext(MotionPolicyContext);
  const spring = createMemo(() => {
    const own = props.spring;
    const inherited = parent?.spring();
    if (own === undefined) return inherited;
    return {
      stiffness: readNumber(own.stiffness) ?? inherited?.stiffness,
      damping: readNumber(own.damping) ?? inherited?.damping,
      mass: readNumber(own.mass) ?? inherited?.mass,
      precision: readNumber(own.precision) ?? inherited?.precision,
      velocityPrecision: readNumber(own.velocityPrecision) ?? inherited?.velocityPrecision,
    };
  });
  const policy = {
    spring,
    reducedMotion: () => props.reducedMotion ?? parent?.reducedMotion(),
  };
  return provide(MotionPolicyContext, policy, props);
}

export interface LayoutGroupProps {
  readonly children?: NativeChild;
}

let nextLayoutGroup = 0;

/** Scopes shared `layoutId` matching to this owner and the current native surface. */
export function LayoutGroup(props: LayoutGroupProps): NativeChild {
  return provide(LayoutGroupContext, ++nextLayoutGroup, props);
}

export type TransitionMode = TransitionEffect;
/** Direction that incoming content moves in slide mode. */
export type TransitionDirection = "left" | "right" | "up" | "down";

export interface TransitionProps<T> extends Omit<NativeElementProps, "children"> {
  /** Replaces the current view when its value changes. */
  readonly value: T;
  /** Content effect. Defaults to fade. */
  readonly mode?: TransitionMode | undefined;
  /** Direction of incoming motion in slide mode. Defaults to left. */
  readonly direction?: TransitionDirection | undefined;
  /** Slide travel in CSS pixels. Defaults to 24. */
  readonly distance?: number | undefined;
  /** Duration of the content effect in milliseconds. Defaults to 200. */
  readonly duration?: number | undefined;
  /** Renders the current value in its own owner. The argument is not reactive. */
  readonly children: (value: T) => NativeChild;
}

function pageRoot(content: NativeChild): NativeChild {
  if (content == null || typeof content === "boolean" || content === "") return content;
  if (typeof content === "object" && !Array.isArray(content)) return content;
  // Slide translates immediate layout children; primitive text and dynamic fragments
  // need a containing box, while a page with its own native root does not.
  const page = createElement("box");
  exclusiveSlot(page, content);
  return page;
}

/** Swaps keyed content inside a stable box. Only current content stays in the native tree. */
export function Transition<T>(props: TransitionProps<T>): NativeNode {
  const node = createElement("box");
  spread(
    node,
    omit(
      props,
      "value",
      "mode",
      "direction",
      "distance",
      "duration",
      "children",
      "layout",
      "layoutId",
      "layoutKey",
    ),
    true,
  );
  const keyed = createMemo<{ value: T; revision: number }>(
    previous => {
      const value = props.value;
      return previous !== undefined && Object.is(value, previous.value)
        ? previous
        : { value, revision: previous === undefined ? 0 : previous.revision + 1 };
    },
    { sync: true },
  );
  const transition = createMemo(
    () => {
      const { revision } = keyed();
      const effect = props.mode ?? "fade";
      const durationMs = props.duration ?? 200;
      let dx = 0;
      let dy = 0;
      if (effect === "slide") {
        const distance = props.distance ?? 24;
        if (!Number.isFinite(distance) || distance < 0) {
          throw new RangeError("slide distance must be finite and nonnegative");
        }
        switch (props.direction ?? "left") {
          case "right":
            dx = -distance;
            break;
          case "up":
            dy = distance;
            break;
          case "down":
            dy = -distance;
            break;
          case "left":
            dx = distance;
            break;
        }
      }
      return { revision, effect, dx, dy, durationMs };
    },
    { sync: true },
  );
  const page = createMemo(
    () => {
      const { value } = keyed();
      return untrack(() => pageRoot(props.children(value)));
    },
    { sync: true },
  );
  // Both bindings install their own effects; construction must not subscribe the parent.
  untrack(() => {
    bindLayoutProjection(bridgeFor(node), node, () => props, transition);
    exclusiveSlot(node, page);
  });
  return node;
}
