import { createSignal } from "#solid";
let observed = false;
let dirty = false;
let counter = 0;
const [revision, setRevision] = createSignal(0, {
  ownedWrite: true,
  unobserved() {
    observed = false;
    dirty = false;
  },
});
export function trackTreeOrder(): number {
  observed = true;
  dirty = false;
  revision();
  return counter;
}
export function invalidateTreeOrder(): void {
  // Imperative focus reads can precede Solid's next signal commit.
  counter += 1;
  if (!observed || dirty) return;
  dirty = true;
  setRevision(counter);
}
