import {
  Show,
  createEffect,
  createSignal,
  mountStylesheet,
  observeGeometry,
  renderApp,
  setTransformOverride,
} from "@hewel/zgui";
import type { NativeNode, NativeTransformOverride } from "@hewel/zgui";

export const hostApiVersion = 1;

const css = `
.viewport { position: fixed; left: 0; top: 0; width: 240px; height: 180px; overflow: hidden; background: linear-gradient(90deg, #253950 30%, #e7ad59 30%, #e7ad59 50%, #375f85 50%); }
.stage { position: absolute; left: 0; top: 0; width: 160px; height: 100px; transform-origin: 0 0; }
.card { position: absolute; left: 24px; top: 16px; width: 64px; height: 48px; border: 2px solid #e5f2ff; border-radius: 9px; box-shadow: 0 3px 7px #000a, inset 0 2px 3px #fff4; background: #b4c7e655; backdrop-filter: blur(8px) saturate(1.2); align-items: center; justify-content: center; color: #071824; }
.overlap { position: absolute; left: 70px; top: 38px; width: 61px; height: 39px; border-radius: 7px; background: #9dc6e33f; backdrop-filter: blur(4px); pointer-events: none; }
.glyph { width: 12px; height: 12px; }
.controls { position: fixed; top: 190px; left: 0; height: 34px; gap: 8px; }
.controls control { width: 70px; background: #214363; color: white; }
.report { position: fixed; top: 231px; left: 0; }
.observation { position: fixed; top: 250px; left: 0; }
`;

const initial = { x: 0, y: 0, scale: 1 };

function Stage(props: {
  transform: NativeTransformOverride | null;
  imperative: boolean;
  onClick: () => void;
}) {
  const [stage, setStage] = createSignal<NativeNode | null>(null);
  const cssTransform = () => {
    const { x, y, scale } = (props.imperative ? null : props.transform) ?? initial;
    return `translate(${x}px, ${y}px) scale(${scale})`;
  };
  createEffect(
    () => [stage(), props.imperative ? props.transform : null] as const,
    ([node, override]) => {
      if (node) setTransformOverride(node, override);
    },
  );
  const [card, setCard] = createSignal<NativeNode | null>(null);
  const [geometry, setGeometry] = createSignal("");
  observeGeometry(card, "borderBox", ({ x, y, width, height }) => {
    setGeometry(`${x},${y},${width},${height}`);
  });
  return (
    <>
      <box class="viewport">
        <box class="stage" ref={setStage} style={{ transform: cssTransform() }}>
          <control
            class="card"
            ref={setCard}
            testId="card"
            ariaLabel="Glass card"
            onClick={() => props.onClick()}
          >
            <vector class="glyph" viewBox="0 0 12 12" d="M6 0 8 4 12 6 8 8 6 12 4 8 0 6 4 4 Z" />
            <text>Glass</text>
          </control>
          <box class="overlap" />
        </box>
      </box>
      <text class="observation" testId="geometry">
        {geometry()}
      </text>
    </>
  );
}

export function mount(root: NativeNode): () => void {
  return renderApp(() => {
    mountStylesheet("transform-replay", css);
    const [transform, setTransform] = createSignal<NativeTransformOverride | null>(null);
    const [imperative, setImperative] = createSignal(false);
    const [revision, setRevision] = createSignal(1);
    const [clicks, setClicks] = createSignal(0);
    return (
      <>
        <Show when={revision()} keyed>
          {() => (
            <Stage
              transform={transform()}
              imperative={imperative()}
              onClick={() => setClicks(n => n + 1)}
            />
          )}
        </Show>
        <row class="controls">
          <control testId="pan" onClick={() => setTransform({ x: 83, y: 18, scale: 1 })}>
            Pan
          </control>
          <control testId="zoom" onClick={() => setTransform({ x: 83, y: 18, scale: 1.5 })}>
            Zoom
          </control>
          <control testId="remount" onClick={() => setRevision(n => n + 1)}>
            Remount
          </control>
          <control
            testId="imperative"
            onClick={() => {
              setImperative(true);
              setTransform(null);
            }}
          >
            Override
          </control>
        </row>
        <text class="report" testId="clicks">
          {clicks()}
        </text>
      </>
    );
  }, root);
}
