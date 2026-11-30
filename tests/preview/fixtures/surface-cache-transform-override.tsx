import {
  createEffect,
  createSignal,
  mountStylesheet,
  renderApp,
  setSurfaceCache,
  setTransformOverride,
} from "@hewel/zgui";
import type { NativeNode } from "@hewel/zgui";

export const hostApiVersion = 1;

const css = `
.viewport {
  position: fixed;
  left: 0;
  top: 0;
  width: 320px;
  height: 220px;
  overflow: hidden;
  background: #171923;
}
.stage {
  position: absolute;
  left: 0;
  top: 0;
  width: 320px;
  height: 220px;
  transform: translate(0px, 0px);
  transform-origin: 0 0;
}
.artboard {
  position: absolute;
  left: 16px;
  top: 16px;
  width: 140px;
  height: 110px;
  overflow: hidden;
  border-radius: 10px;
  background: #f8fafc;
}
.stripe {
  position: absolute;
  left: 0;
  top: 0;
  width: 140px;
  height: 52px;
  background: linear-gradient(90deg, #2b6cb0 0%, #ed8936 100%);
}
.glass {
  position: absolute;
  left: 14px;
  top: 22px;
  width: 112px;
  height: 40px;
  border-radius: 8px;
  border: 1px solid #ffffff88;
  background: #ffffff55;
  backdrop-filter: blur(4px);
}
.btn {
  position: absolute;
  left: 14px;
  top: 70px;
  width: 112px;
  height: 26px;
  border-radius: 6px;
  background: #2b6cb0;
  color: #ffffff;
  align-items: center;
  justify-content: center;
}
.btn[data-active="true"] {
  background: #38a169;
}
.controls {
  position: fixed;
  top: 230px;
  left: 0;
  height: 32px;
  gap: 6px;
}
.controls control {
  width: 66px;
  background: #2d3748;
  color: #ffffff;
}
.report {
  position: fixed;
  top: 268px;
  left: 0;
}
`;

export function mount(root: NativeNode): () => void {
  return renderApp(() => {
    mountStylesheet("surface-cache-transform-override", css);
    const [stage, setStage] = createSignal<NativeNode | null>(null);
    const [artboard, setArtboard] = createSignal<NativeNode | null>(null);
    const [transform, setTransform] = createSignal({ x: 0, y: 0, scale: 1 });
    const [cached, setCached] = createSignal(true);
    const [clicks, setClicks] = createSignal(0);

    createEffect(
      () => [stage(), transform()] as const,
      ([node, t]) => {
        if (node) setTransformOverride(node, t);
      },
    );
    createEffect(
      () => [artboard(), cached()] as const,
      ([node, enabled]) => {
        if (node) setSurfaceCache(node, enabled);
      },
    );

    return (
      <>
        <box class="viewport">
          <box class="stage" ref={setStage}>
            <box class="artboard" ref={setArtboard} testId="artboard">
              <box class="stripe" />
              <box class="glass" />
              <control
                class="btn"
                testId="btn"
                data-active={clicks() > 0 ? "true" : undefined}
                onClick={() => setClicks(n => n + 1)}
              >
                <text>Action</text>
              </control>
            </box>
          </box>
        </box>
        <row class="controls">
          <control testId="pan" onClick={() => setTransform({ x: 74, y: 22, scale: 1 })}>
            Pan
          </control>
          <control testId="zoom" onClick={() => setTransform({ x: 74, y: 22, scale: 1.5 })}>
            Zoom
          </control>
          <control testId="cache-off" onClick={() => setCached(false)}>
            Off
          </control>
          <control testId="cache-on" onClick={() => setCached(true)}>
            On
          </control>
        </row>
        <text class="report" testId="clicks">
          {clicks()}
        </text>
      </>
    );
  }, root);
}
