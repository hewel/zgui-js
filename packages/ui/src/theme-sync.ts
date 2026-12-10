import { createContext } from "#solid";
import type { UiBridge } from "./host.js";
import type { Accessor } from "./types.js";

/** Reactive `:root` tokens for managed child regions owned under a `<ThemeProvider>`. */
export const ThemeCssContext = createContext<Accessor<string> | null>(null);

/** Active theme stylesheet scope on a document bridge so same-document portals reuse it. */
export interface ThemeScope {
  readonly bridge: UiBridge;
  /** Class name (`zui-theme-...`) for a nested provider, or `null` when tokens target `:root`. */
  readonly scopeClass: string | null;
}

export const ThemeScopeContext = createContext<ThemeScope | null>(null);
