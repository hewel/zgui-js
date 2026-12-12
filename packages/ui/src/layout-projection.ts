import {
  createContext,
  createRenderEffect,
  createSignal,
  onCleanup,
  runWithOwner,
  useContext,
} from "#solid";
import type { Owner } from "#solid";
import { reducedMotionFor, type UiBridge } from "./host.js";
import type { NativeElementProps, NativeNode } from "./types.js";

export type LayoutProp = "layout" | "layoutId" | "layoutKey";
export type LayoutProps = Pick<NativeElementProps, LayoutProp>;
export type TransitionEffect = "fade" | "fade-through" | "slide" | "instant";

export interface ProjectionSpring {
  readonly stiffness?: number | undefined;
  readonly damping?: number | undefined;
  readonly mass?: number | undefined;
  readonly precision?: number | undefined;
  readonly velocityPrecision?: number | undefined;
}

export interface ContentTransition {
  readonly revision: number;
  readonly effect: TransitionEffect;
  readonly dx: number;
  readonly dy: number;
  readonly durationMs: number;
}

export interface NativeProjection {
  readonly mode: "none" | "position" | "size" | "both";
  readonly spring: ProjectionSpring | undefined;
  readonly reducedMotion: boolean;
  readonly group: number;
  readonly shared: string | undefined;
  readonly identity: number;
  readonly transition: ContentTransition | undefined;
}

export interface MotionPolicy {
  readonly spring: () => ProjectionSpring | undefined;
  readonly reducedMotion: () => boolean | undefined;
}

export const MotionPolicyContext = /*#__PURE__*/ createContext<MotionPolicy | null>(null);
export const LayoutGroupContext = /*#__PURE__*/ createContext(0);

interface PropBinding {
  readonly props: LayoutProps;
  readonly invalidate: () => void;
}

const bindings = /*#__PURE__*/ new WeakMap<NativeNode, PropBinding>();

export function isLayoutProp(name: string): name is LayoutProp {
  return name === "layout" || name === "layoutId" || name === "layoutKey";
}

export function hasLayoutProps(props: Record<string, unknown>): boolean {
  return (
    Object.hasOwn(props, "layout") ||
    Object.hasOwn(props, "layoutId") ||
    Object.hasOwn(props, "layoutKey")
  );
}

export function bindLayoutProjection(
  bridge: UiBridge,
  node: NativeNode,
  read: () => LayoutProps,
  content?: () => ContentTransition,
): void {
  const policy = useContext(MotionPolicyContext);
  const group = useContext(LayoutGroupContext);
  let key: LayoutProps["layoutKey"];
  let identity = 0;
  let registered = false;
  createRenderEffect<NativeProjection | null>(
    () => {
      const { layout, layoutId, layoutKey } = read();
      if (!Object.is(layoutKey, key)) {
        key = layoutKey;
        identity += 1;
      }
      const shared = group !== 0 && layout !== false ? layoutId : undefined;
      const mode =
        layout === false
          ? "none"
          : layout === true
            ? "both"
            : (layout ?? (shared !== undefined || content ? "both" : "none"));
      if (mode === "none" && content === undefined) return null;
      return {
        mode,
        spring: policy?.spring(),
        reducedMotion: policy?.reducedMotion() ?? reducedMotionFor(bridge),
        group: shared === undefined ? 0 : group,
        shared,
        identity,
        transition: content?.(),
      };
    },
    next => {
      if (next !== null || registered) bridge.setLayoutProjection(node, next);
      registered = next !== null;
    },
    { sync: true },
  );
  onCleanup(() => {
    if (registered) bridge.setLayoutProjection(node, null);
  });
}

function assignLayoutProp(props: LayoutProps, name: LayoutProp, value: unknown): boolean {
  switch (name) {
    case "layout":
      if (
        value !== undefined &&
        typeof value !== "boolean" &&
        value !== "position" &&
        value !== "size" &&
        value !== "both"
      ) {
        throw new TypeError('layout must be a boolean or "position", "size", or "both"');
      }
      if (props.layout === value) return false;
      props.layout = value;
      break;
    case "layoutId":
      if (value !== undefined && typeof value !== "string") {
        throw new TypeError("layoutId must be a string");
      }
      if (props.layoutId === value) return false;
      props.layoutId = value;
      break;
    case "layoutKey":
      if (value !== undefined && typeof value !== "string" && typeof value !== "number") {
        throw new TypeError("layoutKey must be a string or number");
      }
      if (Object.is(props.layoutKey, value)) return false;
      props.layoutKey = value;
      break;
  }
  return true;
}

export function setLayoutProp(
  bridge: UiBridge,
  node: NativeNode,
  name: LayoutProp,
  value: unknown,
  owner: Owner | null,
): void {
  const existing = bindings.get(node);
  if (existing !== undefined) {
    if (assignLayoutProp(existing.props, name, value)) existing.invalidate();
    return;
  }
  const props: LayoutProps = {};
  if (!assignLayoutProp(props, name, value)) return;
  runWithOwner(owner, () => {
    const [revision, setRevision] = createSignal(0, { ownedWrite: true });
    bindings.set(node, { props, invalidate: () => setRevision(n => n + 1) });
    onCleanup(() => bindings.delete(node));
    bindLayoutProjection(bridge, node, () => {
      revision();
      return props;
    });
  });
}
