import { MotionConfig, Show, createSignal, renderApp, type NativeNode } from "@hewel/zgui";

export const hostApiVersion = 1;

export function mount(root: NativeNode) {
  return renderApp(() => {
    const [expanded, setExpanded] = createSignal(false);
    const [moved, setMoved] = createSignal(false);
    const [reduced, setReduced] = createSignal(false);
    const [hits, setHits] = createSignal(0);
    return (
      <MotionConfig spring={{ stiffness: 81, damping: 18, mass: 1 }} reducedMotion={reduced()}>
        <row class="actions">
          <control testId="toggle-card" onClick={() => setExpanded(value => !value)}>
            Toggle card
          </control>
          <control testId="reduce-motion" onClick={() => setReduced(true)}>
            Reduce motion
          </control>
          <text testId="hits">{hits()}</text>
        </row>
        <column class="card-stack" data-expanded={expanded() ? "yes" : "no"}>
          <column class="card" layout>
            <text class="copy" testId="intro">
              Wrapping text must keep stable glyphs and line breaks while this settings card changes
              size.
            </text>
            <Show when={expanded()}>
              <text class="copy">
                The expanded card adds a second paragraph. It wraps to several lines without a fixed
                height. This makes the following rows move even when the viewport stays the same
                size.
              </text>
            </Show>
          </column>
          <box class="following-row" layout="position" />
          <box class="plain-row" layout={false} />
        </column>
        <box class="motion-area" data-moved={moved() ? "yes" : "no"}>
          <box class="moving-parent" layout>
            <box class="moving-child" layout>
              <control
                ariaLabel="Moving button"
                class="moving-button"
                layout="position"
                onPointerDown={() => setMoved(true)}
                onClick={() => setHits(n => n + 1)}
              />
            </box>
          </box>
        </box>
      </MotionConfig>
    );
  }, root);
}
