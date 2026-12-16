// Light or dark: as the system says, or as chosen in the header (kept in this browser). The colours in app.css are
// `light-dark()` pairs, so setting `color-scheme` on the page is all it takes; charts read `theme.dark`.

import { store } from './notebook';

export type ThemeChoice = 'system' | 'light' | 'dark';

const KEY = 'pintaildb-notebook-theme';
const media = window.matchMedia('(prefers-color-scheme: dark)');

export const theme = $state<{ choice: ThemeChoice; dark: boolean }>({ choice: 'system', dark: media.matches });

function apply() {
  theme.dark = theme.choice === 'dark' || (theme.choice === 'system' && media.matches);
  document.documentElement.style.colorScheme = theme.choice === 'system' ? 'light dark' : theme.choice;
}

export function chooseTheme(choice: ThemeChoice) {
  theme.choice = choice;
  store.set(KEY, choice);
  apply();
}

const saved = store.get<string>(KEY, 'system');
theme.choice = saved === 'light' || saved === 'dark' ? saved : 'system';
media.addEventListener('change', apply);
apply();
