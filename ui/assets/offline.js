// Offline downloads: a document can be saved whole (voice and words) into a cache the service
// worker owns, so it opens and plays with no connection at all. /api stays network-only for
// everything else.
import { api, enc, h, sleep, toast } from './util.js';

const state = { list: {}, loaded: false, busy: new Set() };
export const bus = new EventTarget();
const emit = (t, d = {}) => bus.dispatchEvent(new CustomEvent(t, { detail: d }));

function swReady() {
  if (!('serviceWorker' in navigator)) return Promise.reject(new Error('This browser cannot keep offline copies.'));
  return navigator.serviceWorker.ready;
}

// One request/response exchange with the worker; onMessage sees progress messages first.
async function ask(msg, onMessage) {
  const reg = await swReady();
  const target = navigator.serviceWorker.controller || reg.active;
  if (!target) throw new Error('Offline storage is still starting. Try again in a moment.');
  return new Promise((resolve, reject) => {
    const ch = new MessageChannel();
    let timer = 0;
    const arm = () => {
      clearTimeout(timer);
      timer = setTimeout(() => reject(new Error('Offline storage did not answer.')), 60000);
    };
    arm();
    ch.port1.onmessage = (e) => {
      const m = e.data || {};
      if (onMessage && onMessage(m)) { arm(); return; }
      clearTimeout(timer);
      if (m.type === 'offline:error') reject(new Error(m.message || 'The offline copy could not be saved.'));
      else resolve(m);
    };
    target.postMessage(msg, [ch.port2]);
  });
}

export async function refresh() {
  try {
    const m = await ask({ type: 'offline:list' });
    state.list = (m && m.list) || {};
  } catch { /* the list stays as it was; offline UI is cosmetic until the worker is up */ }
  state.loaded = true;
  emit('change', { list: state.list });
  return state.list;
}

export const list = () => state.list;
export const has = (id) => !!state.list[id];
export const busy = (id) => state.busy.has(id);

export function fmtBytes(n) {
  const b = Number(n) || 0;
  if (b < 1024) return `${b} B`;
  if (b < 1024 * 1024) return `${Math.round(b / 1024)} KB`;
  return `${(b / (1024 * 1024)).toFixed(b < 10 * 1024 * 1024 ? 1 : 0)} MB`;
}

// Voice every part on the server (a job), then hand the manifest to the worker to store.
export async function download(doc, { onProgress } = {}) {
  if (state.busy.has(doc.id)) throw new Error('This document is already being saved.');
  state.busy.add(doc.id);
  emit('change', { list: state.list });
  try {
    const { job } = await api.post(`/api/docs/${enc(doc.id)}/download`, {});
    let j = { status: 'queued', progress: 0 };
    for (;;) {
      try { j = await api.get(`/api/jobs/${enc(job)}`); } catch (e) { throw e; }
      if (onProgress) onProgress({ phase: 'voice', status: j.status, detail: j.detail, progress: Number(j.progress) || 0 });
      if (j.status === 'done' || j.status === 'error') break;
      await sleep(1200);
    }
    if (j.status !== 'done') throw new Error(j.detail || 'The voice could not finish.');
    const man = await api.get(`/api/docs/${enc(doc.id)}/download/manifest`);
    const res = await ask({ type: 'offline:save', id: doc.id, manifest: man }, (m) => {
      if (m.type === 'offline:progress') {
        if (onProgress) onProgress({ phase: 'save', done: m.done, total: m.total });
        return true;
      }
      return false;
    });
    await refresh();
    return res;
  } finally {
    state.busy.delete(doc.id);
    emit('change', { list: state.list });
  }
}

export async function remove(id) {
  await ask({ type: 'offline:remove', id });
  try { await api.del(`/api/docs/${enc(id)}/download`); } catch { /* the local copy is what matters */ }
  await refresh();
}

// ---------- Settings: Downloads ----------
export function renderSettings(box) {
  box.replaceChildren();
  const items = Object.entries(state.list).sort((a, b) => (b[1].at || 0) - (a[1].at || 0));
  box.append(h('h3', { class: 'h3', text: 'Downloads' }),
    h('p', { class: 'small muted', text: items.length
      ? 'Saved on this device. They open and play without a connection.'
      : 'Nothing is saved yet. Open a document and choose Download for offline.' }));
  if (!items.length) return;
  const ul = h('ul', { class: 'offline-list' });
  for (const [id, it] of items) {
    const row = h('li', { class: 'offline-row' },
      h('div', { class: 'offline-row__txt' },
        h('p', { class: 'offline-row__t', text: it.title || 'Untitled' }),
        h('p', { class: 'small muted', text: `${fmtBytes(it.bytes)} · ${it.segs} part${it.segs === 1 ? '' : 's'}` })),
      h('button', { class: 'key', type: 'button', text: 'Remove', onclick: async (e) => {
        const b = e.currentTarget; b.disabled = true;
        try { await remove(id); toast(`Removed “${it.title || 'the offline copy'}”`); renderSettings(box); }
        catch (err) { toast(err.message); b.disabled = false; }
      } }));
    ul.append(row);
  }
  box.append(ul);
}

export function initOffline() {
  refresh().catch(() => {});
  return state;
}
