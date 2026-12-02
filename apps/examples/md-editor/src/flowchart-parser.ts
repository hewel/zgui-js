const MAX_SOURCE = 16_384;
const MAX_NODES = 48;
const MAX_EDGES = 96;
const MAX_LABEL = 256;
const MAX_GRAPH_TEXT = 8_192;

export type Shape = "rectangle" | "rounded" | "stadium" | "diamond" | "circle";
type Node = { id: string; label: string; shape: Shape };
type Edge = { from: number; to: number; label: string | undefined };

export type Flowchart = {
  direction: "LR" | "TB";
  nodes: Node[];
  edges: Edge[];
};

const shapes: readonly [open: string, close: string, shape: Shape][] = [
  ["([", "])", "stadium"],
  ["((", "))", "circle"],
  ["[", "]", "rectangle"],
  ["(", ")", "rounded"],
  ["{", "}", "diamond"],
];
const unsupportedShapes = ["[[", "[(", "[/", "[\\", "{{", "(((", "(-"];
const reserved =
  /^(?:end|subgraph|direction|flowchart|graph|style|linkStyle|classDef|class|click|accTitle|accDescr)$/;

class Line {
  private offset = 0;
  private readonly id = /[a-z\d_]+(?:-[a-z\d_]+)*/iy;
  private readonly space = /[ \t]+/y;

  constructor(
    private readonly text: string,
    private readonly number: number,
  ) {}

  get done() {
    return this.offset === this.text.length;
  }

  fail(reason: string): never {
    throw new Error(`Flowchart line ${this.number}: ${reason}`);
  }

  skipSpace(): boolean {
    this.space.lastIndex = this.offset;
    if (!this.space.test(this.text)) return false;
    this.offset = this.space.lastIndex;
    return true;
  }

  take(token: string): boolean {
    if (!this.text.startsWith(token, this.offset)) return false;
    this.offset += token.length;
    return true;
  }

  groupSeparator(): boolean {
    if (!this.take("&")) return false;
    if (!/[ \t]/.test(this.text[this.offset - 2] ?? "") || !this.skipSpace()) {
      this.fail("expected spaces around &");
    }
    return true;
  }

  private label(close: string): string {
    this.skipSpace();
    const quoted = this.take('"');
    const end = this.text.indexOf(quoted ? '"' : close, this.offset);
    if (end < 0) this.fail("unclosed label");
    const value = this.text.slice(this.offset, end).trim();
    if (!value || value.length > MAX_LABEL) this.fail(`label must be 1–${MAX_LABEL} characters`);
    if (
      (!quoted && /[[\](){}|"]/.test(value)) ||
      (!quoted && close === "-->" && value.includes("--")) ||
      /[`\p{Cc}\p{Surrogate}]/u.test(value) ||
      /<(?:[!?]|\/?[a-z][\w:-]*(?=[\s/>]))/i.test(value) ||
      /&(?:#[\da-z]+|[a-z][\da-z]*);|#[\da-z]+;/i.test(value) ||
      /\bfa[blrs]?:fa-[\w-]+/.test(value)
    ) {
      this.fail("unsupported label syntax; use plain text");
    }
    this.offset = end;
    if (quoted) {
      this.offset++;
      this.skipSpace();
    }
    if (!this.take(close)) this.fail("expected end of label");
    this.skipSpace();
    return value;
  }

  node(): { id: string; declaration?: Pick<Node, "label" | "shape"> } {
    this.id.lastIndex = this.offset;
    const id = this.id.exec(this.text)?.[0];
    if (!id || id.length > 64 || reserved.test(id)) this.fail("expected supported node ID");
    this.offset = this.id.lastIndex;
    if (unsupportedShapes.some(token => this.text.startsWith(token, this.offset))) {
      this.fail("unsupported node shape");
    }
    for (const [open, close, shape] of shapes) {
      if (this.take(open)) return { id, declaration: { label: this.label(close), shape } };
    }
    this.skipSpace();
    return { id };
  }

  arrow(): string | undefined {
    if (this.take("-->")) {
      this.skipSpace();
      return this.take("|") ? this.label("|") : undefined;
    }
    if (this.take("--") && this.skipSpace()) return this.label("-->");
    return this.fail("expected -->, -->|label|, or -- label -->");
  }
}

/** The intentionally closed, non-executable subset used by the Markdown preview. */
export function parseFlowchart(source: string): Flowchart {
  if (source.length > MAX_SOURCE) throw new Error("Flowchart source is too long");
  const nodes: Node[] = [];
  const nodeIndex = new Map<string, number>();
  const edges: Edge[] = [];
  let direction: "LR" | "TB" | undefined;
  let textLength = 0;

  function nodeGroup(line: Line): number[] {
    const group: number[] = [];
    do {
      line.skipSpace();
      const { id, declaration } = line.node();
      let index = nodeIndex.get(id);
      if (index === undefined) {
        if (nodes.length === MAX_NODES) line.fail(`more than ${MAX_NODES} nodes`);
        index = nodes.length;
        nodeIndex.set(id, index);
        nodes.push({ id, ...(declaration ?? { label: id, shape: "rectangle" }) });
      } else if (declaration) {
        nodes[index] = { id, ...declaration };
      }
      group.push(index);
    } while (line.groupSeparator());
    return group;
  }

  for (const [index, raw] of source.split(/\r\n?|\n/).entries()) {
    let text = raw.replace(/^[ \t]+/, "");
    if (!text) continue;
    if (text.startsWith("%%")) {
      if (/^%%[ \t]*\{/.test(text)) {
        throw new Error(`Flowchart line ${index + 1}: directives are unsupported`);
      }
      continue;
    }
    if (!direction) {
      const header = /^(?:flowchart|graph)[ \t]+(LR|TD|TB)[ \t]*(?=;|$)/.exec(text);
      if (!header) {
        throw new Error(`Flowchart line ${index + 1}: expected flowchart LR, TD, or TB`);
      }
      direction = header[1] === "LR" ? "LR" : "TB";
      text = text.slice(header[0].length);
    }
    const line = new Line(text, index + 1);
    while (!line.done) {
      if (line.skipSpace() || line.take(";")) continue;
      let from = nodeGroup(line);
      while (!line.done && !line.take(";")) {
        const label = line.arrow();
        const to = nodeGroup(line);
        const count = from.length * to.length;
        if (edges.length + count > MAX_EDGES) line.fail(`more than ${MAX_EDGES} edges`);
        textLength += count * (label?.length ?? 0);
        if (textLength > MAX_GRAPH_TEXT) line.fail("total label text is too long");
        for (const a of from) for (const b of to) edges.push({ from: a, to: b, label });
        from = to;
      }
    }
  }
  if (!direction || !nodes.length) throw new Error("Flowchart has no nodes");
  for (const node of nodes) textLength += node.label.length;
  if (textLength > MAX_GRAPH_TEXT) throw new Error("Flowchart total label text is too long");
  return { direction, nodes, edges };
}
