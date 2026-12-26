// Light or dark: as the system says, or as chosen in the header (kept in this browser). The colours in app.css are
// `light-dark()` pairs, so setting `color-scheme` on the page is all it takes; charts read `theme.dark`. The colour
// set (teal, or one of the others) is apart from that, and each has a light and a dark side.

import { store } from './notebook';

export type ThemeChoice = 'system' | 'light' | 'dark';
export const palettes = ['teal', 'indigo', 'amber', 'contrast'] as const;
export type Palette = (typeof palettes)[number];
export const paletteName: Record<Palette, string> = { teal: 'Teal', indigo: 'Indigo', amber: 'Amber', contrast: 'Contrast' };

const KEY = 'pintaildb-notebook-theme';
const PALETTE = 'pintaildb-notebook-palette';
const media = window.matchMedia('(prefers-color-scheme: dark)');

export const theme = $state<{ choice: ThemeChoice; dark: boolean; palette: Palette }>({ choice: 'system', dark: media.matches, palette: 'teal' });

function apply() {
  theme.dark = theme.choice === 'dark' || (theme.choice === 'system' && media.matches);
  document.documentElement.style.colorScheme = theme.choice === 'system' ? 'light dark' : theme.choice;
}

export function chooseTheme(choice: ThemeChoice) {
  theme.choice = choice;
  store.set(KEY, choice);
  apply();
}

export function choosePalette(palette: Palette) {
  theme.palette = palette;
  store.set(PALETTE, palette);
  // app.css: each set but the first (teal) replaces the colours under :root[data-palette]
  document.documentElement.dataset.palette = palette;
}

const kept = store.get<string>(PALETTE, 'teal');
theme.palette = palettes.find((p) => p === kept) ?? 'teal';
document.documentElement.dataset.palette = theme.palette;
const saved = store.get<string>(KEY, 'system');
theme.choice = saved === 'light' || saved === 'dark' ? saved : 'system';
media.addEventListener('change', apply);
apply();
