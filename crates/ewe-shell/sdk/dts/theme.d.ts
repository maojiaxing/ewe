export interface ThemeColors {
  background: string;
  canvas: string;
  chrome: string;
  surface: string;
  popover: string;
  raised: string;
  hover: string;
  selected: string;
  border: string;
  input: string;
  foreground: string;
  muted: string;
  dim: string;
  accent: string;
  accent_foreground: string;
  solid: string;
  solid_foreground: string;
  selection: string;
  working: string;
  blocked: string;
  done: string;
  idle: string;
  unknown: string;
  ansi0: string;
  ansi1: string;
  ansi2: string;
  ansi3: string;
  ansi4: string;
  ansi5: string;
  ansi6: string;
  ansi7: string;
  ansi8: string;
  ansi9: string;
  ansi10: string;
  ansi11: string;
  ansi12: string;
  ansi13: string;
  ansi14: string;
  ansi15: string;
  [key: string]: string;
}

export interface ThemeMeta {
  name: string;
  is_dark: boolean;
  source: string;
}

/**
 * Returns every resolved theme color by name (`background`, `surface`, `canvas`, `chrome`,
 * `popover`, `raised`, `hover`, `selected`, `border`, `input`, `foreground`, `muted`, `dim`,
 * `accent`, `accent_foreground`, `solid`, `solid_foreground`, `selection`, `working`,
 * `blocked`, `done`, `idle`, `unknown`, `ansi0`..`ansi15`).
 */
export function theme(): ThemeColors;

/**
 * Returns the active theme metadata (`name`, `is_dark`, `source`).
 */
export function themeMeta(): ThemeMeta;
