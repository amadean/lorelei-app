// Shared app state backed by the live API.
import { api, enc, toast } from './util.js';

export const S = {
  settings: { voice: null, speed: 1, theme: 'auto', skip_refs: true, podcast_voices: [] },
  lexicon: {},
  presets: {},
  library: [],
};

export async function loadSettings() {
  const cached = (() => { try { return JSON.parse(localStorage.getItem('lorelei:settings') || 'null'); } catch { return null; } })();
  if (cached) Object.assign(S.settings, cached.settings || {}, {});
  if (!navigator.onLine) {
    if (cached) { S.lexicon = cached.lexicon || {}; S.presets = cached.presets || {}; }
    return S.settings;   // no request to fail while offline
  }
  try {
    const d = await api.get('/api/settings');
    Object.assign(S.settings, (d && d.settings) || {});
    S.lexicon = (d && d.lexicon) || {};
    S.presets = (d && d.presets) || {};
    try { localStorage.setItem('lorelei:settings', JSON.stringify({ settings: S.settings, lexicon: S.lexicon, presets: S.presets })); } catch { /* private mode */ }
  } catch (e) {
    if (!cached) throw e;
  }
  return S.settings;
}

export async function saveSettings(patch) {
  Object.assign(S.settings, patch);
  try { localStorage.setItem('lorelei:settings', JSON.stringify({ settings: S.settings, lexicon: S.lexicon, presets: S.presets })); } catch { /* private mode */ }
  if (!navigator.onLine) return S.settings;   // keep it locally; the server hears about it when the connection returns
  try {
    const d = await api.put('/api/settings', S.settings);
    if (d && d.settings) Object.assign(S.settings, d.settings);
  } catch (e) { toast(`Settings not saved: ${e.message}`); }
}

const docCache = new Map();
export function getDoc(id, { fresh = false } = {}) {
  if (fresh || !docCache.has(id)) {
    const p = api.get(`/api/docs/${enc(id)}`);
    docCache.set(id, p);
    p.catch(() => { if (docCache.get(id) === p) docCache.delete(id); });
  }
  return docCache.get(id);
}
export function forgetDoc(id) { docCache.delete(id); }

export const go = (id) => { location.hash = `#/read/${enc(id)}`; };
