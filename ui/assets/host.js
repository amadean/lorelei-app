// Feature host: the contract every feature module builds on.
//
// A feature lives in /assets/features/<name>.js (+ optional <name>.css) and exports
// `default function init(host)`. It adds UI only through the registries below, so features
// never edit core files and never collide with each other.
//
//   host.add(slot, item)   register an item into a slot (see SLOTS); returns an unregister fn
//   host.items(slot, ctx)  the items of a slot whose `when(ctx)` passes, in `order`
//   host.bus               app events: route, library, opened, chapter, para, marks, word, settings
//   host.player / host.reader / host.store / host.ui / host.api   the live app objects
//
// Item shape (all optional except what the slot needs): { id, label, sub, icon, order, when(ctx), run(ctx) }
import { $, $$, h, icon, api, enc, toast, openSheet, closeSheet, fmtMin, pct, kindLabel, byline, cover, tcover, getVoice, fillFace } from './util.js';

export const SLOTS = {
  docActions: 'rows in the reader "This document" sheet; run({doc})',
  libraryDocActions: 'rows in a library item menu; run({doc})',
  librarySections: 'blocks above the library list; render(container) re-run on every library load',
  importButtons: 'extra buttons in the "Add to library" row; run()',
  discoverSections: 'blocks on the Discover page; render(container)',
  readerButtons: 'icon buttons in the reader top bar; run({doc})',
  trayButtons: 'chips in the player tray; run({doc}); paint(btn) optional',
  wordActions: 'reader word menu (right-click / long-press); run({doc, p, off, word, text})',
  selectionActions: 'toolbar on selected reader text; run({doc, p, start, end, text})',
  settingsSections: 'sections at the end of Settings; render(container)',
  tocTabs: 'extra tabs in the Contents sheet; render(container, {doc})',
  views: 'full pages at #/x/<id>; { id, title, nav (tab label, optional), render(container, params) }',
};

const reg = Object.fromEntries(Object.keys(SLOTS).map((k) => [k, []]));
export const bus = new EventTarget();
export const emit = (type, detail = {}) => bus.dispatchEvent(new CustomEvent(type, { detail }));

export const host = {
  SLOTS, bus, emit,
  api, enc,
  ui: { $, $$, h, icon, toast, openSheet, closeSheet, fmtMin, pct, kindLabel, byline, cover, tcover, getVoice, fillFace, makeSheet, popover, closePopover },
  player: null, reader: null, store: null,   // filled in by app.js once the core is up
  add(slot, item) {
    if (!reg[slot]) throw new Error(`Unknown slot "${slot}". Slots: ${Object.keys(SLOTS).join(', ')}`);
    const it = { order: 100, ...item };
    reg[slot].push(it);
    reg[slot].sort((a, b) => (a.order ?? 100) - (b.order ?? 100));
    emit('slots', { slot });
    return () => { const k = reg[slot].indexOf(it); if (k >= 0) reg[slot].splice(k, 1); emit('slots', { slot }); };
  },
  items(slot, ctx = {}) {
    return (reg[slot] || []).filter((it) => { try { return !it.when || it.when(ctx); } catch { return false; } });
  },
};
window.Lorelei = host; // handy in devtools and for the Android shell

// ---------- generic UI pieces ----------
export function makeSheet(id, title, { small = false } = {}) {
  let d = document.getElementById(id);
  if (d) return { el: d, body: d.querySelector('.sheet__body'), head: d.querySelector('.h2') };
  d = h('dialog', { class: `sheet${small ? ' sheet--small' : ''}`, id, 'aria-labelledby': `${id}H` },
    h('div', { class: 'sheet__head' }, h('h2', { class: 'h2', id: `${id}H`, text: title }),
      h('button', { class: 'key key--icon js-close', type: 'button', 'aria-label': 'Close' }, icon('x'))),
    h('div', { class: 'sheet__body' }));
  d.addEventListener('click', (e) => { if (e.target === d || e.target.closest('.js-close')) d.close(); });
  document.body.append(d);
  return { el: d, body: d.querySelector('.sheet__body'), head: d.querySelector('.h2') };
}

let pop = null;
export function closePopover() { if (pop) { pop.remove(); pop = null; } }
// A small menu anchored to an element or a point: items = [{label, icon, run}]
export function popover(anchor, items, { x, y, label = 'Actions' } = {}) {
  closePopover();
  if (!items.length) return null;
  const menu = h('div', { class: 'pop', role: 'menu', 'aria-label': label });
  for (const it of items) {
    const b = h('button', { class: 'pop__b', type: 'button', role: 'menuitem' }, it.icon ? icon(it.icon) : null, h('span', { text: it.label }));
    b.addEventListener('click', (e) => { e.stopPropagation(); closePopover(); try { it.run && it.run(); } catch (err) { toast(err.message); } });
    menu.append(b);
  }
  document.body.append(menu);
  const r = anchor ? anchor.getBoundingClientRect() : { left: x, right: x, top: y, bottom: y };
  const mw = menu.offsetWidth, mh = menu.offsetHeight;
  let left = Math.min(Math.max(8, (anchor ? r.right - mw : r.left)), innerWidth - mw - 8);
  let top = r.bottom + 6; if (top + mh > innerHeight - 8) top = Math.max(8, r.top - mh - 6);
  menu.style.left = `${left}px`; menu.style.top = `${top}px`;
  pop = menu;
  const b0 = menu.querySelector('button'); if (b0) b0.focus({ preventScroll: true });
  return menu;
}
addEventListener('pointerdown', (e) => { if (pop && !pop.contains(e.target)) closePopover(); }, true);
addEventListener('keydown', (e) => { if (e.key === 'Escape' && pop) { e.stopPropagation(); closePopover(); } }, true);
addEventListener('scroll', () => closePopover(), { passive: true });

// ---------- rendering helpers the core calls at its render points ----------
export function renderRows(container, slot, ctx) {
  container.replaceChildren(...host.items(slot, ctx).map((it) => {
    const b = h('button', { class: 'opt', type: 'button', dataset: { feat: it.id || '' } }, icon(it.icon || 'spark'),
      h('span', {}, it.label, it.sub ? h('span', { class: 'small muted', text: typeof it.sub === 'function' ? it.sub(ctx) : it.sub }) : null));
    b.addEventListener('click', () => { const d = b.closest('dialog'); if (d) d.close(); it.run && it.run(ctx); });
    return b;
  }));
}
export function renderBlocks(container, slot, ctx) {
  container.replaceChildren();
  for (const it of host.items(slot, ctx)) {
    const box = h('div', { class: 'feat-block', dataset: { feat: it.id || '' } });
    container.append(box);
    try { const r = it.render && it.render(box, ctx); if (r && r.catch) r.catch((e) => box.replaceChildren(h('p', { class: 'small import__err', text: e.message }))); }
    catch (e) { box.replaceChildren(h('p', { class: 'small import__err', text: e.message })); }
  }
}
export function renderButtons(container, slot, ctx, cls = 'key key--icon') {
  container.replaceChildren(...host.items(slot, ctx).map((it) => {
    const b = h('button', { class: cls, type: 'button', 'aria-label': it.label, title: it.label, dataset: { feat: it.id || '' } }, icon(it.icon || 'spark'),
      cls.includes('chip') || cls.includes('key--wide') ? h('span', { text: it.label }) : null);
    b.addEventListener('click', () => it.run && it.run(ctx));
    if (it.paint) { try { it.paint(b, ctx); } catch { /* cosmetic */ } }
    return b;
  }));
}

// ---------- loading feature modules ----------
export async function loadFeatures() {
  let list = [];
  if (!navigator.onLine) return [];
  try { list = (await api.get('/api/features')).web || []; } catch { return []; }
  const cssFrag = document.createDocumentFragment();
  for (const f of list) {
    if (f.css) cssFrag.append(h('link', { rel: 'stylesheet', href: `/assets/features/${enc(f.name)}.css` }));
  }
  if (cssFrag.childNodes.length) document.head.append(cssFrag);
  // Fetch all feature modules in parallel, then run init() in manifest order.
  const mods = await Promise.all(list.map((f) => import(`/assets/features/${enc(f.name)}.js`)
    .then((mod) => ({ f, mod }))
    .catch((err) => ({ f, err }))));
  const loaded = [];
  for (const { f, mod, err } of mods) {
    if (err) {
      console.warn(`Feature "${f.name}" failed to load:`, err); // eslint-disable-line no-console
      toast(`The ${f.name} feature failed to load.`);
      continue;
    }
    try {
      const init = mod.default || mod.init;
      if (typeof init === 'function') await init(host);
      loaded.push(f.name);
    } catch (e) {
      console.warn(`Feature "${f.name}" failed to load:`, e); // eslint-disable-line no-console
      toast(`The ${f.name} feature failed to load.`);
    }
  }
  host.loadedFeatures = loaded;
  emit('features', { loaded });
  return loaded;
}
