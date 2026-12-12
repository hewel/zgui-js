import {
  LayerSurface,
  MotionConfig,
  PopupSurface,
  Show,
  createMemo,
  createSignal,
  renderApp,
  type NativeNode,
} from "@hewel/zgui";

export const hostApiVersion = 1;

export function mount(root: NativeNode) {
  return renderApp(() => {
    const [anchor, setAnchor] = createSignal<NativeNode>();
    const [panel, setPanel] = createSignal<NativeNode>();
    const [open, setOpen] = createSignal(false);
    const [tall, setTall] = createSignal(false);
    const [hits, setHits] = createSignal(0);
    const [dismissals, setDismissals] = createSignal(0);
    const region = createMemo(() => {
      const node = panel();
      return node ? [node] : undefined;
    });
    return (
      <>
        <row class="actions">
          <control testId="toggle-height" onClick={() => setTall(value => !value)}>
            Toggle height
          </control>
          <text testId="popup-status">{`Hits: ${hits()}, dismissed: ${dismissals()}`}</text>
        </row>
        <LayerSurface
          name="panel-bar"
          output="one"
          anchor={["top", "left"]}
          width={240}
          height={48}
        >
          <control ref={setAnchor} class="anchor" testId="open-panel" onClick={() => setOpen(true)}>
            Open panel
          </control>
        </LayerSurface>
        <Show when={open()}>
          <PopupSurface
            name="motion-panel"
            parent="panel-bar"
            anchorNode={anchor()}
            offset={{ x: tall() ? 4 : 0, y: 0 }}
            placement={{ anchor: "bottom-left", gravity: "bottom-right", reactive: true }}
            width={160}
            height="auto"
            minHeight={48}
            maxHeight={180}
            geometryInsets={12}
            inputRegion={region() ?? "empty"}
            blurRegion={region() ?? "none"}
            onDismiss={() => {
              setOpen(false);
              setPanel(undefined);
              setDismissals(n => n + 1);
            }}
          >
            <MotionConfig spring={{ stiffness: 81, damping: 18, mass: 1 }}>
              <box class="popup-bleed">
                <control
                  ariaLabel="Panel action"
                  ref={setPanel}
                  class="popup-panel"
                  layout="size"
                  data-tall={tall() ? "yes" : "no"}
                  onClick={() => setHits(n => n + 1)}
                />
              </box>
            </MotionConfig>
          </PopupSurface>
        </Show>
      </>
    );
  }, root);
}
