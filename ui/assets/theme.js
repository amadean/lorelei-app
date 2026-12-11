import { S, saveSettings } from './store.js';
import { $$, setIcon } from './util.js';

const mq = matchMedia('(prefers-color-scheme: dark)');
export function resolvedTheme() {
  const t = S.settings.theme;
  return t === 'dark' || t === 'light' ? t : (mq.matches ? 'dark' : 'light');
}
export function applyTheme() {
  const r = resolvedTheme();
  document.documentElement.dataset.theme = r;
  try { localStorage.setItem('lorelei-theme', r); } catch { /* private mode */ }
  const meta = document.querySelector('meta[name=theme-color]');
  if (meta) meta.content = r === 'dark' ? '#0C1216' : '#E3EAE6';
  for (const b of $$('.js-theme')) {
    setIcon(b, r === 'dark' ? 'sun' : 'moon');
    b.setAttribute('aria-label', r === 'dark' ? 'Switch to light theme' : 'Switch to dark theme');
  }
}
export function setTheme(t) { saveSettings({ theme: t }); applyTheme(); }
export function toggleTheme() { setTheme(resolvedTheme() === 'dark' ? 'light' : 'dark'); }
mq.addEventListener('change', () => { if (S.settings.theme === 'auto') applyTheme(); });
try { const t = localStorage.getItem('lorelei-theme'); if (t) document.documentElement.dataset.theme = t; } catch { /* ignore */ }
