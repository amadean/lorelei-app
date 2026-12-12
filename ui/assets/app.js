// Lorelei: router, theme, drag and drop, service worker, feature host.
import { $, $$, h, toast, wireSheets, closeSheet, api, enc } from './util.js';
import { S, loadSettings } from './store.js';
import * as store from './store.js';
import { applyTheme, toggleTheme } from './theme.js';
import { loadLibrary, wireImport, wireDiscover, showDiscover, importFiles, flushDeletes } from './library.js';
import * as reader from './reader.js';
import { openReader, leaveReader, saveProgress, R } from './reader.js';
import { onReaderKey } from './controls.js';
import { wireSheetUI, openSettings } from './sheets.js';
import { host, emit, loadFeatures, renderBlocks, renderButtons } from './host.js';
import { initOffline } from './offline.js';

const views = { library: $('#library'), discover: $('#discover'), reader: $('#reader'), x: $('#xview') };
let current = '';

function paintTabs() {
  const tabs = $('#tabs');
  for (const a of $$('.tab[data-feat]', tabs)) a.remove();
  for (const v of host.items('views')) if (v.nav) tabs.append(h('a', { class: 'tab', href: `#/x/${v.id}`, dataset: { tab: `x:${v.id}`, feat: v.id }, text: v.nav }));
}

async function route() {
  const hash = location.hash || '#/library';
  // PWA shortcuts: /#/continue picks up the last book, /#/add opens the link field.
  if (hash === '#/continue') {
    let target = '#/library';
    try {
      const d = await api.get('/api/library');
      const items = (d && d.items) || [];
      const pick = items.find((x) => (x.progress || 0) < 0.995 && ((x.position && x.position.updated) || x.opened)) || items[0];
      if (pick) target = pick.kind === 'audiobook' ? `#/x/listen/${enc(pick.id)}` : `#/read/${enc(pick.id)}`;
    } catch { /* the library itself will explain */ }
    location.hash = target;
    return;
  }
  if (hash === '#/add') {
    location.hash = '#/library';
    setTimeout(() => { const b = $('.js-mode[data-mode=link]'); if (b) b.click(); }, 350);
    return;
  }
  const m = hash.match(/^#\/read\/(.+)$/);
  const x = hash.match(/^#\/x\/([\w-]+)(?:\/(.*))?$/);
  const name = m ? 'reader' : x ? 'x' : hash.startsWith('#/discover') ? 'discover' : 'library';
  for (const d of $$('dialog[open]')) closeSheet(d);
  if (name !== 'reader') leaveReader();
  const key = x ? `x:${x[1]}` : name;
  const changed = key !== current; current = key;
  for (const [k, v] of Object.entries(views)) v.hidden = k !== name;
  $('#homebar').hidden = name === 'reader';
  document.body.dataset.view = name;
  for (const t of $$('.tab')) { if (t.dataset.tab === key) t.setAttribute('aria-current', 'page'); else t.removeAttribute('aria-current'); }
  emit('route', { name, key, params: x ? decodeURIComponent(x[2] || '') : '' });
  if (name === 'reader') { await openReader(decodeURIComponent(m[1])); return; }
  if (changed) window.scrollTo({ top: 0 });
  if (name === 'x') {
    const v = host.items('views').find((it) => it.id === x[1]);
    document.title = `${(v && v.title) || 'Lorelei'} · Lorelei`;
    const box = $('#xview');
    if (!v) { box.replaceChildren(h('p', { class: 'muted', text: 'This page is not available.' })); return; }
    box.replaceChildren();
    try { await v.render(box, decodeURIComponent(x[2] || '')); } catch (e) { box.replaceChildren(h('p', { class: 'import__err', text: e.message })); }
    return;
  }
  if (name === 'library') { document.title = 'Lorelei'; await loadLibrary(); renderBlocks($('#featLibrary'), 'librarySections', {}); }
  else { document.title = 'Discover · Lorelei'; showDiscover(); renderBlocks($('#featDiscover'), 'discoverSections', {}); }
}

function wireDrop() {
  const drop = $('#drop');
  let depth = 0;
  const hasFiles = (e) => e.dataTransfer && [...e.dataTransfer.types].includes('Files');
  addEventListener('dragenter', (e) => { if (!hasFiles(e)) return; e.preventDefault(); depth++; drop.hidden = false; });
  addEventListener('dragover', (e) => { if (hasFiles(e)) e.preventDefault(); });
  addEventListener('dragleave', (e) => { if (!hasFiles(e)) return; depth = Math.max(0, depth - 1); if (!depth) drop.hidden = true; });
  addEventListener('drop', async (e) => {
    if (!hasFiles(e)) return;
    e.preventDefault(); depth = 0; drop.hidden = true;
    const files = [...e.dataTransfer.files]; if (!files.length) return;
    if (current !== 'library') location.hash = '#/library';
    await importFiles(files);
  });
}

function wireKeys() {
  addEventListener('keydown', (e) => {
    if (e.defaultPrevented) return;
    if (e.key === 'Escape' && !$('#toast').hidden) $('#toast').hidden = true;
    if (current !== 'reader' || document.querySelector('dialog[open]')) return;
    const t = e.target;
    if (t && (t.closest('input, textarea, select, [contenteditable]') || (t.closest('button, a') && (e.key === ' ' || e.key === 'Enter')))) {
      if (!(t.id === 'play' && e.key === ' ')) return;
    }
    onReaderKey(e);
  });
}

// Feature slots that live in static places render whenever the slot changes or the app context does.
function paintStaticSlots() {
  const ctx = { doc: R.doc };
  renderButtons($('#featImport'), 'importButtons', {}, 'key key--wide');
  renderButtons($('#featReaderButtons'), 'readerButtons', ctx);
  renderButtons($('#featTray'), 'trayButtons', ctx, 'key chip');
  paintTabs();
}

async function init() {
  // Inside the Tauri app: the bridge first (it rewrites file URLs and knows the data dir),
  // then the first-run key card. In a browser both steps are no-ops.
  if (window.LoreleiBridge) {
    try { await window.LoreleiBridge.boot(); } catch (e) { console.warn('bridge boot failed', e); } // eslint-disable-line no-console
    // The scripted run starts before the first-run card, because it drives that card.
    if (window.LoreleiBridge.selftest) window.LoreleiBridge.maybeSelftest();
    const ready = await window.LoreleiBridge.gate();
    if (!ready) return;   // the first-run card is still up
  }
  wireSheets(); wireSheetUI(); wireImport(); wireDiscover(); wireDrop(); wireKeys();
  for (const b of $$('.js-theme')) b.addEventListener('click', toggleTheme);
  for (const b of $$('.js-settings')) b.addEventListener('click', () => { for (const d of $$('dialog[open]')) closeSheet(d); openSettings(); });
  try { await loadSettings(); } catch (e) { toast(`Settings unavailable: ${e.message}`); }
  applyTheme();
  host.player = reader.player; host.reader = reader; host.store = store;
  await loadFeatures();
  paintStaticSlots();
  host.bus.addEventListener('slots', paintStaticSlots);
  reader.bus.addEventListener('opened', paintStaticSlots);
  for (const t of ['opened', 'chapter', 'para', 'marks']) reader.bus.addEventListener(t, (e) => emit(t, { ...e.detail, doc: R.doc }));
  addEventListener('hashchange', route);
  addEventListener('pagehide', () => { flushDeletes(); if (R.doc && (R.active || reader.player.playing)) saveProgress(true); });
  document.addEventListener('visibilitychange', () => { if (document.visibilityState === 'hidden' && R.doc && (R.active || reader.player.playing)) saveProgress(true); });
  await route();
  if (!window.LoreleiBridge && 'serviceWorker' in navigator && location.protocol !== 'file:') navigator.serviceWorker.register('/sw.js').catch(() => {});
  initOffline();
  void S;
}
init();
