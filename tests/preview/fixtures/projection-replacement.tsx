import {
  Image,
  LayoutGroup,
  MotionConfig,
  Show,
  Transition,
  createSignal,
  renderApp,
  type NativeNode,
} from "@hewel/zgui";

type Page = "a" | "b" | "c";
type Side = "left" | "right";

export const hostApiVersion = 1;

function View(props: { page: Page; side: Side; onActivate: (page: Page) => void }) {
  return (
    <box class="page" data-page={props.page}>
      <Image class="artwork" src="assets/red.png" layoutId="artwork" />
      <control
        class="page-action"
        testId={`${props.side}-action-${props.page}`}
        ariaLabel={`${props.side} action ${props.page}`}
        tabIndex={0}
        onClick={() => props.onActivate(props.page)}
      />
    </box>
  );
}

function Lane(props: { page: Page; side: Side; onActivate: (page: Page) => void }) {
  return (
    <box class="lane" data-side={props.side}>
      <LayoutGroup>
        <Transition class="slot" value={props.page} mode="fade-through" duration={320}>
          {page => <View page={page} side={props.side} onActivate={props.onActivate} />}
        </Transition>
      </LayoutGroup>
    </box>
  );
}

export function mount(root: NativeNode) {
  return renderApp(() => {
    const [page, setPage] = createSignal<Page>("a");
    const [show, setShow] = createSignal(true);
    const [hits, setHits] = createSignal("");
    const activate = (page: Page) => setHits(log => log + page);
    return (
      <MotionConfig spring={{ stiffness: 81, damping: 18, mass: 1 }}>
        <row class="actions">
          <control testId="open-a" onClick={() => setPage("a")}>
            A
          </control>
          <control testId="open-b" onClick={() => setPage("b")}>
            B
          </control>
          <control testId="open-c" onClick={() => setPage("c")}>
            C
          </control>
          <control testId="dispose" onClick={() => setShow(false)}>
            Remove views
          </control>
          <text testId="hits">{`Hits: ${hits() || "-"}`}</text>
          <control testId="tab-start" tabIndex={0}>
            Focus start
          </control>
        </row>
        <Show when={show()}>
          <Lane side="left" page={page()} onActivate={activate} />
          <Lane side="right" page={page()} onActivate={activate} />
        </Show>
      </MotionConfig>
    );
  }, root);
}
