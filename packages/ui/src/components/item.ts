import { createContext, createSignal, onCleanup, omit, useContext } from "#solid";
import { createElement, mergeProps, spread } from "../renderer/index.js";
import type { NativeElementProps, NativeNode } from "../types.js";
import {
  classes,
  element,
  forbidChildren,
  part,
  provide,
  slot,
  useStylesheet,
  withDefaults,
} from "./shared.js";
import { sheet } from "./generated/ItemStyle.js";
import { sheet as partSheet } from "./generated/ItemPartStyle.js";
import { sheet as groupSheet } from "./generated/ItemGroupStyle.js";

export type ItemVariant = "default" | "outline" | "muted";
export type ItemSize = "md" | "sm";
export type ItemMediaVariant = "default" | "icon" | "image";
export interface ItemProps extends NativeElementProps {
  variant?: ItemVariant;
  size?: ItemSize;
}
export interface ItemMediaProps extends NativeElementProps {
  variant?: ItemMediaVariant;
}
export interface ItemSeparatorProps extends Omit<NativeElementProps, "children"> {
  children?: never;
}
export type ItemGroupProps = NativeElementProps;
export type ItemContentProps = NativeElementProps;
export type ItemTitleProps = NativeElementProps;
export type ItemDescriptionProps = NativeElementProps;
export type ItemActionsProps = NativeElementProps;
export type ItemHeaderProps = NativeElementProps;
export type ItemFooterProps = NativeElementProps;

const ItemContext = /*#__PURE__*/ createContext<(() => void) | null>(null);

export const ItemContent = /*#__PURE__*/ part("box", partSheet, "zui-item__content");
export const ItemTitle = /*#__PURE__*/ part("label", partSheet, "zui-item__title");
export const ItemActions = /*#__PURE__*/ part("box", partSheet, "zui-item__actions");
export const ItemHeader = /*#__PURE__*/ part("box", partSheet, "zui-item__header");
export const ItemFooter = /*#__PURE__*/ part("box", partSheet, "zui-item__footer");

export function Item(props: ItemProps = {}): NativeNode {
  useStylesheet(sheet);
  useStylesheet(partSheet);
  const rest = omit(props, "variant", "size");
  const [descriptions, setDescriptions] = createSignal(0, { ownedWrite: true });
  const node = createElement("box");
  spread(
    node,
    mergeProps(
      rest,
      withDefaults(
        {
          get "data-variant"() {
            return props.variant ?? "default";
          },
          get "data-size"() {
            return props.size ?? "md";
          },
        },
        rest,
      ),
      {
        get __zguiClass() {
          return classes(
            sheet.className,
            "zui-item",
            props.variant === "outline" && "zui-item--outline",
            props.variant === "muted" && "zui-item--muted",
            props.size === "sm" && "zui-item--sm",
            descriptions() > 0 && "zui-item--described",
          );
        },
      },
    ),
    true,
  );
  slot(
    node,
    provide(
      ItemContext,
      () => {
        setDescriptions(count => count + 1);
        onCleanup(() => setDescriptions(count => count - 1));
      },
      rest,
    ),
  );
  return node;
}

export function ItemMedia(props: ItemMediaProps = {}): NativeNode {
  useStylesheet(partSheet);
  const rest = omit(props, "variant");
  return element(
    "box",
    mergeProps(
      rest,
      withDefaults(
        {
          get "data-variant"() {
            return props.variant ?? "default";
          },
        },
        rest,
      ),
      {
        get __zguiClass() {
          return classes(
            "zui-item__media",
            props.variant === "icon" && "zui-item__media--icon",
            props.variant === "image" && "zui-item__media--image",
          );
        },
      },
    ),
  );
}

const descriptionPart = /*#__PURE__*/ part("box", partSheet, "zui-item__description");
export function ItemDescription(props: ItemDescriptionProps = {}): NativeNode {
  useContext(ItemContext)?.();
  return descriptionPart(props);
}

export const ItemGroup = /*#__PURE__*/ part("box", groupSheet, groupSheet.className, {
  role: "list",
});

export function ItemSeparator(props: ItemSeparatorProps = {}): NativeNode {
  useStylesheet(groupSheet);
  forbidChildren("ItemSeparator", props);
  return element(
    "box",
    mergeProps(
      props,
      withDefaults({ role: "genericContainer" as const, ariaHidden: true }, props),
      {
        get __zguiClass() {
          return classes("zui-item__separator");
        },
      },
    ),
  );
}
