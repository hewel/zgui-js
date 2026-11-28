import {
  createSignal,
  mountShellStylesheet,
  mountStylesheet,
  PopupSurface,
  renderApp,
  Show,
  WindowSurface,
} from "@hewel/zgui";
import type { NativeNode, SurfaceInsets } from "@hewel/zgui";

export const hostApiVersion = 1;

function ShadowCardContent(props: {
  setCard: (node: NativeNode) => void;
  hits: () => number;
  onHit: () => void;
}) {
  mountStylesheet("shadow-root", ":root { background-color: transparent; }");
  return (
    <column
      testId="shadow-bleed"
      style={{
        display: "flex",
        flexDirection: "column",
        padding: "28px",
        boxSizing: "border-box",
        backgroundColor: "transparent",
      }}
    >
      <control
        ref={props.setCard}
        testId="shadow-panel"
        style={{
          width: "360px",
          height: "200px",
          borderRadius: "16px",
          backgroundColor: "#2563eb",
        }}
        onClick={() => props.onHit()}
      >
        <text testId="shadow-hits">{`shadow=${props.hits()}`}</text>
      </control>
    </column>
  );
}

export function mount(root: NativeNode) {
  return renderApp(() => {
    mountShellStylesheet("reset", ":root { padding: 0; }");
    const [bodyHeight, setBodyHeight] = createSignal(120);
    const [popupHeight, setPopupHeight] = createSignal<number | "auto">("auto");
    const [windowWidth, setWindowWidth] = createSignal(480);
    const [windowTitle, setWindowTitle] = createSignal("Settings");
    const [showShaped, setShowShaped] = createSignal(false);
    const [shapedHits, setShapedHits] = createSignal(0);
    const [showShadow, setShowShadow] = createSignal(false);
    const [shadowCard, setShadowCard] = createSignal<NativeNode>();
    const [shadowHits, setShadowHits] = createSignal(0);
    const [shadowInsets, setShadowInsets] = createSignal<SurfaceInsets>(28);
    return (
      <column>
        <control testId="set-260" onClick={() => setBodyHeight(260)}>
          Set 260
        </control>
        <control testId="set-700" onClick={() => setBodyHeight(700)}>
          Set 700
        </control>
        <control testId="set-80" onClick={() => setBodyHeight(80)}>
          Set 80
        </control>
        <control testId="fix-popup" onClick={() => setPopupHeight(180)}>
          Fix popup height
        </control>
        <control testId="auto-popup" onClick={() => setPopupHeight("auto")}>
          Restore auto height
        </control>
        <control testId="open-shaped" onClick={() => setShowShaped(true)}>
          Open shaped popup
        </control>
        <control testId="open-shadow" onClick={() => setShowShadow(true)}>
          Open shadow popup
        </control>
        <control
          testId="swap-shadow-insets"
          onClick={() => setShadowInsets({ top: 28, right: 44, bottom: 28, left: 12 })}
        >
          Swap shadow insets
        </control>
        <control
          testId="resize-win"
          onClick={() => {
            setWindowWidth(560);
            setWindowTitle("Settings — Resized");
          }}
        >
          Resize window
        </control>
        <WindowSurface
          name="settings"
          title={windowTitle()}
          appId="z-shell-settings"
          width={windowWidth()}
          height={320}
          minWidth={320}
          minHeight={240}
          decorations="full"
          transparent={false}
        >
          <column
            testId="settings-root"
            style={{ width: "100%", height: "100%", backgroundColor: "#1b202b", padding: "16px" }}
          >
            <text testId="settings-title">{windowTitle()}</text>
          </column>
        </WindowSurface>
        <PopupSurface
          name="auto-menu"
          parent="settings"
          anchorRect={{ x: 16, y: 16, width: 80, height: 28 }}
          width={240}
          height={popupHeight()}
          minHeight={48}
          maxHeight={400}
        >
          <scroll
            testId="auto-scroll"
            style={{
              height: popupHeight() === "auto" ? undefined : "100%",
              maxHeight: "100vh",
              backgroundColor: "#243044",
            }}
          >
            <box
              testId="auto-body"
              style={{ width: "100%", height: `${bodyHeight()}px`, backgroundColor: "#3b82f6" }}
            >
              <text testId="auto-label">{`h=${bodyHeight()}`}</text>
            </box>
          </scroll>
        </PopupSurface>
        <Show when={showShaped()}>
          <PopupSurface
            name="shaped-menu"
            parent="settings"
            anchorRect={{ x: 120, y: 16, width: 80, height: 28 }}
            width={200}
            height={160}
            inputRegion={[{ x: 0, y: 0, width: 120, height: 60 }]}
          >
            <column style={{ width: "200px", height: "160px" }}>
              <control
                testId="inside-hit"
                style={{ width: "100px", height: "40px", backgroundColor: "#22c55e" }}
                onClick={() => setShapedHits(n => n + 1)}
              >
                <text testId="shaped-hits">{`hits=${shapedHits()}`}</text>
              </control>
              <control
                testId="outside-hit"
                style={{
                  width: "100px",
                  height: "40px",
                  marginTop: "40px",
                  backgroundColor: "#ef4444",
                }}
                onClick={() => setShapedHits(n => n + 10)}
              >
                <text>outside</text>
              </control>
            </column>
          </PopupSurface>
        </Show>
        <Show when={showShadow()}>
          <PopupSurface
            name="shadow-card"
            parent="settings"
            anchorRect={{ x: 16, y: 60, width: 80, height: 28 }}
            width={360}
            height="auto"
            minHeight={80}
            maxHeight={320}
            geometryInsets={shadowInsets()}
            inputRegion={shadowCard() ? [shadowCard()!] : []}
            blurRegion={shadowCard() ? [shadowCard()!] : []}
          >
            <ShadowCardContent
              setCard={setShadowCard}
              hits={shadowHits}
              onHit={() => setShadowHits(n => n + 1)}
            />
          </PopupSurface>
        </Show>
      </column>
    );
  }, root);
}
