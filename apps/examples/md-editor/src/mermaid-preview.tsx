import {
  For,
  Show,
  createMemo,
  createSignal,
  getDocumentSelection,
  observeGeometry,
  setDocumentSelection,
  untrack,
} from "@hewel/zgui";
import type { Accessor, NativeChild, NativeNode, NativeSize } from "@hewel/zgui";
import { flowchartLabels, layoutFlowchart, parseFlowchart } from "./flowchart.js";
import type { Flowchart, FlowchartLabel, MeasuredFlowchartLabel } from "./flowchart.js";

function FlowchartLabelProbe(props: {
  readonly label: FlowchartLabel;
  readonly onSize: (size: NativeSize) => void;
}) {
  const [node, setNode] = createSignal<NativeNode | null>(null);
  observeGeometry(node, "contentSize", size => props.onSize(size));
  return (
    <text
      ref={setNode}
      class="md-mermaid-label"
      data-edge={props.label.edge === undefined ? undefined : "true"}
    >
      {props.label.text}
    </text>
  );
}

type DiagramProps = {
  readonly dark: Accessor<boolean>;
  readonly index: Accessor<number>;
  readonly children: NativeChild;
};

function tryParseFlowchart(source: string) {
  try {
    return parseFlowchart(source);
  } catch {
    return undefined;
  }
}

export function MermaidPreview(props: DiagramProps & { readonly source: string }) {
  const chart = tryParseFlowchart(untrack(() => props.source));
  return (
    <Show when={chart} fallback={props.children}>
      {parsed => (
        <FlowchartDiagram chart={parsed()} dark={props.dark} index={props.index}>
          {props.children}
        </FlowchartDiagram>
      )}
    </Show>
  );
}

function FlowchartDiagram(props: DiagramProps & { readonly chart: Flowchart }) {
  const chart = untrack(() => props.chart);

  const labels = flowchartLabels(chart);
  const measurements = new Array<MeasuredFlowchartLabel>(labels.length);
  let remaining = labels.length;
  const [measured, setMeasured] = createSignal(false);
  const scene = createMemo(() => {
    if (!measured()) return undefined;
    const dark = props.dark();
    try {
      return layoutFlowchart(chart, measurements, dark);
    } catch {
      return undefined;
    }
  });
  function measure(label: FlowchartLabel, index: number, size: NativeSize) {
    if (measurements[index]) return;
    measurements[index] = { ...label, ...size };
    if (--remaining === 0) setMeasured(true);
  }

  return (
    <Show
      when={measured()}
      fallback={
        // Measure at a fixed origin; placed labels must not feed geometry back into the layout.
        <box class="md-mermaid-probe" ariaHidden>
          {labels.map((label, index) => (
            <FlowchartLabelProbe label={label} onSize={size => measure(label, index, size)} />
          ))}
        </box>
      }
    >
      <Show when={scene()} fallback={props.children}>
        {drawing => (
          <scroll
            class="md-mermaid-viewport"
            testId={`mermaid-diagram-${props.index()}`}
            ariaLabel="Mermaid flowchart"
            style={{ width: `${drawing().width}px` }}
          >
            <box
              class="md-mermaid-scene"
              documentSelection
              data-dark={props.dark() ? "true" : undefined}
              style={{ width: `${drawing().width}px`, height: `${drawing().height}px` }}
            >
              <vector
                class="md-mermaid-vector"
                testId={`mermaid-vector-${props.index()}`}
                ariaHidden
                svg={drawing().svg}
              />
              <For each={drawing().labels} keyed={label => label.key}>
                {label => (
                  <text
                    class="md-mermaid-label"
                    data-edge={label().edge === undefined ? undefined : "true"}
                    onDblClick={event => {
                      const selection = getDocumentSelection(event.currentTarget);
                      if (!selection?.isCollapsed) return;
                      const node = selection.focus.node;
                      setDocumentSelection(
                        selection.container,
                        { node, offset: 0 },
                        { node, offset: label().text.length },
                      );
                    }}
                    style={{
                      left: `${label().left}px`,
                      top: `${label().top}px`,
                    }}
                  >
                    {label().text}
                  </text>
                )}
              </For>
            </box>
          </scroll>
        )}
      </Show>
    </Show>
  );
}
