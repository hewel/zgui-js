import { createSignal } from "@hewel/zgui";
import {
  Combobox,
  Icon,
  Select,
  ThemeProvider,
  ToastProvider,
  TreeView,
  headingToward,
  themeTokens,
  toast,
  useTheme,
  useToast,
} from "@hewel/zgui/components";
import type {
  ColorScheme,
  ComboboxProps,
  SelectOption,
  SelectProps,
  Theme,
  ThemeContext,
  ThemePreset,
  ThemeToken,
  ToastController,
  ToastPromiseMessages,
  ToastRecord,
  TreeItemRenderState,
  TreeNodeData,
  TreeViewProps,
} from "@hewel/zgui/components";
import { Icon as IconComponent } from "@hewel/zgui/icons";
import { SliderPrimitive } from "@hewel/zgui/primitives";
import type {
  SliderPrimitiveChildren,
  SliderPrimitiveProps,
  SliderPrimitiveRenderState,
} from "@hewel/zgui/primitives";

const [scheme] = createSignal<ColorScheme>("light");
const preset: ThemePreset = "ocean";
const token: ThemeToken = themeTokens[0];
const light: Theme = { preset, tokens: { [token]: "#102030" } };
const dark: Theme = { preset: "midnight" };
const sameIcon: typeof IconComponent = Icon;

function Themed() {
  const current: ThemeContext | undefined = useTheme();
  return <text>{`${current?.scheme() ?? ""}:${current?.light()?.preset ?? ""}`}</text>;
}

const selectOptions: readonly SelectOption<"a" | "b">[] = [
  { value: "a", label: "Alpha", description: "First" },
  { value: "b", label: "Beta" },
];
const selectProps: SelectProps<"a" | "b"> = {
  options: selectOptions,
  size: "sm",
  defaultValue: "a",
  onValueChange: value => void (value satisfies "a" | "b"),
};
const comboboxProps: ComboboxProps<"a" | "b"> = {
  options: selectOptions,
  placeholder: "Find...",
  onValueChange: value => void (value satisfies "a" | "b"),
};

const treeNodes: readonly TreeNodeData<{ readonly kind: string }>[] = [
  {
    id: "root",
    label: "Root",
    meta: { kind: "dir" },
    children: [{ id: "leaf", label: "Leaf", meta: { kind: "file" } }],
  },
];
const treeProps: TreeViewProps<{ readonly kind: string }> = {
  items: treeNodes,
  virtualize: { itemHeight: 28, overscan: 4 },
  renderItem: (node, state: TreeItemRenderState) => (
    <text>{`${node.label} ${(node.meta?.kind satisfies string | undefined) ?? ""} ${state.depth}`}</text>
  ),
};

const toastPromiseMsgs: ToastPromiseMessages<number> = {
  loading: "Working",
  success: n => `Done ${n.toFixed(0)}`,
  error: err => String(err),
};
function ToastConsumer() {
  const ctrl: ToastController = useToast();
  const list: readonly ToastRecord[] = ctrl.items();
  void toast.promise(Promise.resolve(42), toastPromiseMsgs);
  return <text>{list.length}</text>;
}

const sliderRender: SliderPrimitiveChildren = ({
  value,
  fraction,
  dragging,
  trackRef,
}: SliderPrimitiveRenderState) => (
  <box ref={trackRef}>
    <text>{`${value()} (${Math.round(fraction() * 100)}%) ${dragging()}`}</text>
  </box>
);
const sliderProps: SliderPrimitiveProps = {
  min: 0,
  max: 100,
  step: 5,
  pointerStep: 1,
  defaultValue: 25,
  onValueChange: (next: number) => void next,
  onDraggingChange: (active: boolean) => void active,
  children: sliderRender,
};

const corridorHit: boolean = headingToward(
  { x: 1, y: 2 },
  { x: 3, y: 4 },
  { x: 5, y: 6, width: 7, height: 8 },
);

const tree = (
  <ThemeProvider scheme={scheme()} light={light} dark={dark}>
    <ToastProvider corner="top-right" maxVisible={4}>
      <Themed />
      <ToastConsumer />
      <Select {...selectProps} />
      <Combobox {...comboboxProps} />
      <TreeView {...treeProps} />
      <SliderPrimitive {...sliderProps} />
    </ToastProvider>
  </ThemeProvider>
);

void [sameIcon, corridorHit, tree];
