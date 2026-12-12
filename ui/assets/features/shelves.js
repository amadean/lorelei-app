// Shelves: collections, archive, finished flags, search/sort/filter, multi-select and listening stats.
//
// The library itself stays core's. This feature adds the state around it: the block above the list
// (search, sort, filter chips, collection chips), the extra rows in each item's menu, its own
// filtered list (same stack/slip markup, so it looks like the core one), and the Stats page.
import { docLeft, kindIcon, enc } from '../util.js';

const API = '/api/shelves';
const SORTS = [['recent', 'Recent'], ['title', 'Title'], ['author', 'Author'],
  ['length', 'Length'], ['progress', 'Progress'], ['added', 'Added']];
const FILTERS = [['all', 'All'], ['progress', 'In progress'], ['finished', 'Finished'], ['archived', 'Archived']];

let H, ICON, TOAST, COVER, BYLINE, MAKESHEET, POPOVER, OPENSHEET, APP;

const S = {
  q: '', sort: 'recent', kind: '', filter: 'all', collection: '',
  select: false, sel: new Set(),
  items: [], total: 0, archived: 0,
  collections: [], flags: new Map(), members: new Map(), flagsReady: false,
};
const pending = new Map(); // doc -> delete timer (undo window)
let root = null, listEl = null, noteEl = null, seq = 0, searchTimer = 0, libTimer = 0;
let parts = {}; // the controls we repaint instead of rebuilding

// ---------------------------------------------------------------- helpers

const active = () => !!(S.q.trim() || S.sort !== 'recent' || S.kind || S.filter !== 'all' || S.collection || S.select);
const flagOf = (id) => S.flags.get(id) || { archived: false, completed: false, completed_at: null };
const titleOf = (id) => (S.items.find((i) => i.id === id) || libraryDoc(id) || {}).title || 'That document';
function libraryDoc(id) {
  const lib = (APP.store && APP.store.S && APP.store.S.library) || [];
  return lib.find((d) => d.id === id);
}
function memberOf(id) { return S.members.get(id) || []; }

function fmtSec(sec) {
  const s = Math.round(sec || 0);
  if (s <= 0) return '0 min';
  if (s < 60) return `${s} s`;
  const m = Math.round(s / 60);
  if (m < 60) return `${m} min`;
  const hh = Math.floor(m / 60), mm = m % 60;
  return mm ? `${hh} h ${mm} min` : `${hh} h`;
}
function shortDate(ts) {
  if (!ts) return '';
  return new Date(ts * 1000).toLocaleDateString(undefined, { day: 'numeric', month: 'short' });
}

// ---------------------------------------------------------------- data

async function loadCollections() {
  const d = await APP.api.get(`${API}/collections`);
  S.collections = d.collections || [];
}

async function loadFlags() {
  const [f, m] = await Promise.all([APP.api.get(`${API}/flags`), APP.api.get(`${API}/members`)]);
  S.flags = new Map(Object.entries(f.flags || {}));
  S.members = new Map(Object.entries(m.members || {}));
  S.flagsReady = true;
}

async function load() {
  if (!active()) { S.items = []; paintList(); paint(); return; }
  const my = ++seq;
  const p = new URLSearchParams({ sort: S.sort, filter: S.filter });
  if (S.kind) p.set('kind', S.kind);
  if (S.collection) p.set('collection', S.collection);
  if (S.q.trim()) p.set('q', S.q.trim());
  try {
    const d = await APP.api.get(`${API}/library?${p.toString()}`);
    if (my !== seq) return;
    S.items = d.items || []; S.total = d.total || 0; S.archived = d.archived || 0;
  } catch (e) {
    if (my !== seq) return;
    if (e.status === 404 && S.collection) { S.collection = ''; paint(); load(); return; }
    TOAST(e.message);
    return;
  }
  paintList();
  paint();
}

// Re-read the core library (archive has to leave its list) and our own filtered list.
function syncCore() {
  window.dispatchEvent(new HashChangeEvent('hashchange'));
}
function afterChange() {
  load().catch(() => {});
  loadCollections().then(paint).catch(() => {});
  syncCore();
}

// ---------------------------------------------------------------- the block above the list

function chip(label, pressed, run, cls = '') {
  const b = H('button', { class: `key chip sh-chip${cls ? ' ' + cls : ''}`, type: 'button', 'aria-pressed': String(!!pressed) }, label);
  b.addEventListener('click', run);
  return b;
}

function countTag(n) {
  return n ? H('span', { class: 'sh-n tnum', text: String(n) }) : null;
}

function build(box) {
  root = H('section', { class: 'sh', dataset: { feat: 'shelves' }, 'aria-label': 'Shelves' });

  const q = H('input', { class: 'well sh__q', type: 'search', value: S.q,
    placeholder: 'Search titles, authors and the opening pages', 'aria-label': 'Search the library' });
  q.addEventListener('input', () => {
    clearTimeout(searchTimer);
    searchTimer = setTimeout(() => { S.q = q.value; S.sel.clear(); load().catch(() => {}); }, 220);
  });
  const form = H('form', { class: 'sh__search', role: 'search' }, q);
  form.addEventListener('submit', (e) => { e.preventDefault(); S.q = q.value; S.sel.clear(); load().catch(() => {}); });

  const sort = H('select', { class: 'sh__sel', 'aria-label': 'Sort by' },
    ...SORTS.map(([v, label]) => H('option', { value: v, text: label })));
  sort.value = S.sort;
  sort.addEventListener('change', () => { S.sort = sort.value; load().catch(() => {}); });

  const kind = H('select', { class: 'sh__sel', 'aria-label': 'Kind' });
  kind.addEventListener('change', () => { S.kind = kind.value; S.sel.clear(); load().catch(() => {}); });

  parts = { q, sort, kind, filters: [], collections: null, selectBtn: null, bar: null, barCount: null, kindWrap: null };

  const kindWrap = H('label', { class: 'sh__pick' }, H('span', { class: 'small muted', text: 'Kind' }),
    H('span', { class: 'sh__select' }, kind));
  parts.kindWrap = kindWrap;
  form.append(H('label', { class: 'sh__pick' }, H('span', { class: 'small muted', text: 'Sort' }),
    H('span', { class: 'sh__select' }, sort)), kindWrap);

  const filterRow = H('div', { class: 'sh__row' });
  const chips = H('div', { class: 'sh__chips', role: 'group', 'aria-label': 'Filter the library' });
  parts.filters = FILTERS.map(([value, label]) => {
    const b = chip(label, S.filter === value, () => {
      S.filter = value;
      S.sel.clear();
      load().catch(() => {});
    });
    b.dataset.filter = value;
    return b;
  });
  chips.append(...parts.filters);
  parts.selectBtn = chip('Select', S.select, () => {
    S.select = !S.select;
    if (!S.select) S.sel.clear();
    paint();
    load().catch(() => {});
  });
  filterRow.append(chips, parts.selectBtn);

  const colRow = H('div', { class: 'sh__row sh__row--cols' });
  parts.collections = H('div', { class: 'sh__chips sh__chips--cols', role: 'group', 'aria-label': 'Collections' });
  const manage = H('button', { class: 'key key--icon sh__manage', type: 'button', 'aria-label': 'Manage collections' }, ICON('dots'));
  manage.addEventListener('click', () => openCollectionsSheet());
  parts.manage = manage;
  colRow.append(parts.collections);

  parts.barCount = H('span', { class: 'small' });
  const bar = H('div', { class: 'sh__bar', hidden: true });
  const doneBtn = barBtn('x', 'Done', () => { S.select = false; S.sel.clear(); paint(); load().catch(() => {}); });
  doneBtn.dataset.keep = '1';
  bar.append(parts.barCount,
    barBtn('folder', 'Add to collection', () => openAddSheet([...S.sel])),
    barBtn('check', 'Archive', () => archiveDocs([...S.sel])),
    barBtn('trash', 'Delete', () => removeDocs([...S.sel]), 'sh-danger'),
    doneBtn);
  parts.bar = bar;

  root.append(form, filterRow, colRow, bar);
  box.append(root);
  paint();
}

function barBtn(iconName, label, run, cls = '') {
  const b = H('button', { class: `key chip${cls ? ' ' + cls : ''}`, type: 'button' }, ICON(iconName), H('span', { text: label }));
  b.addEventListener('click', run);
  return b;
}

function paint() {
  if (!root) return;
  parts.sort.value = S.sort;
  // Kinds present in the library right now; hidden when everything is the same kind.
  const kinds = [...new Set(((APP.store && APP.store.S && APP.store.S.library) || []).map((d) => d.kind))];
  parts.kindWrap.hidden = kinds.length < 2;
  if (S.kind && !kinds.includes(S.kind)) S.kind = '';
  const wanted = ['', ...kinds].join('|');
  if (parts.kind.dataset.set !== wanted) {
    parts.kind.dataset.set = wanted;
    parts.kind.replaceChildren(H('option', { value: '', text: 'All kinds' }),
      ...kinds.map((k) => H('option', { value: k, text: kindLabel(k) })));
  }
  parts.kind.value = S.kind;

  const counts = chipCounts();
  for (const b of parts.filters) {
    const on = b.dataset.filter === S.filter;
    b.setAttribute('aria-pressed', String(on));
    b.replaceChildren(document.createTextNode(FILTERS.find(([v]) => v === b.dataset.filter)[1]));
    const n = counts[b.dataset.filter];
    if (n) b.append(countTag(n));
  }
  parts.selectBtn.setAttribute('aria-pressed', String(S.select));

  // Collections: every one, with its count; the active one is pressed.
  const chips = S.collections.map((c) => {
    const on = S.collection === c.id;
    return chip(H('span', {}, H('span', { text: c.name }), countTag(c.count)), on, () => {
      S.collection = on ? '' : c.id;
      S.sel.clear();
      load().catch(() => {});
    }, 'sh-chip--col');
  });
  const add = H('button', { class: 'key chip sh-chip--new', type: 'button' }, ICON('plus'), H('span', { text: 'New collection' }));
  add.addEventListener('click', () => openCollectionsSheet(true));
  parts.collections.replaceChildren(...chips, add, parts.manage);

  const n = S.sel.size;
  parts.bar.hidden = !S.select;
  parts.barCount.replaceChildren(H('b', { text: String(n) }), ' selected');
  for (const b of parts.bar.querySelectorAll('button')) b.disabled = n === 0 && b.dataset.keep !== '1';
}

function kindLabel(k) {
  return APP.ui.kindLabel(k);
}

function chipCounts() {
  const lib = (APP.store && APP.store.S && APP.store.S.library) || [];
  const out = { all: 0, progress: 0, finished: 0, archived: 0 };
  for (const d of lib) {
    const f = flagOf(d.id);
    if (f.archived) { out.archived++; continue; }
    out.all++;
    if (f.completed) out.finished++;
    else if (0 < (d.progress || 0) && (d.progress || 0) < 0.995) out.progress++;
  }
  return out;
}

// ---------------------------------------------------------------- our filtered list

function bar(progress) {
  const i = H('i'); i.style.width = APP.ui.pct(progress);
  return H('div', { class: 'line', role: 'progressbar', 'aria-label': 'Listened', 'aria-valuemin': 0,
    'aria-valuemax': 100, 'aria-valuenow': Math.floor((progress || 0) * 100) }, i);
}

function tag(text) { return H('span', { class: 'sh-tag small muted', text }); }

function slipFor(it) {
  const left = docLeft(it);
  const picked = S.sel.has(it.id);
  const li = H('li', { class: `slip sh-slip${S.select ? ' sh-slip--pick' : ''}${picked ? ' is-picked' : ''}`,
    dataset: { id: it.id } });

  if (S.select) {
    const box = H('input', { class: 'sh-check', type: 'checkbox', 'aria-label': `Select ${it.title || 'Untitled'}` });
    box.checked = picked;
    box.addEventListener('change', () => {
      if (box.checked) S.sel.add(it.id); else S.sel.delete(it.id);
      li.classList.toggle('is-picked', box.checked);
      paint();
    });
    li.append(box);
  }

  const open = H('button', { class: 'slip__btn', type: 'button',
    'aria-label': S.select ? `Select ${it.title || 'Untitled'}` : `Open ${it.title || 'Untitled'}` });
  open.addEventListener('click', () => {
    if (S.select) {
      if (S.sel.has(it.id)) S.sel.delete(it.id); else S.sel.add(it.id);
      paint();
      paintList();
      return;
    }
    location.hash = `#/read/${enc(it.id)}`;
  });

  const f = flagOf(it.id);
  const tail = H('div', { class: 'slip__end' },
    H('p', { class: 'slip__left' }, H('b', { text: left.big }), left.small));
  if (it.archived) tail.append(tag('Archived'));
  else if (f.completed) tail.append(tag('Finished'));
  if (!S.select) {
    const dots = H('button', { class: 'key slip__del', type: 'button', 'aria-label': `Actions for ${it.title || 'Untitled'}`, 'aria-haspopup': 'menu' });
    dots.append(ICON('dots'));
    dots.addEventListener('click', (e) => {
      e.stopPropagation();
      POPOVER(e.currentTarget, menuFor(it), { label: `Actions for ${it.title || 'Untitled'}` });
    });
    tail.append(dots);
  }

  li.append(open, COVER(it),
    H('div', { class: 'slip__body' },
      H('p', { class: 'slip__title', text: it.title || 'Untitled' }),
      H('p', { class: 'slip__by' }, ICON(kindIcon(it.kind)), H('span', { text: BYLINE(it) })),
      bar(it.progress),
      H('p', { class: 'slip__meta small muted', text: `${left.big} · ${left.small}` })),
    tail);
  return li;
}

function menuFor(it) {
  const f = flagOf(it.id);
  const out = [{ label: 'Add to collection', icon: 'folder', run: () => openAddSheet([it.id]) }];
  out.push(f.completed
    ? { label: 'Mark not finished', icon: 'minus', run: () => setFlags(it.id, { completed: false }) }
    : { label: 'Mark finished', icon: 'check', run: () => setFlags(it.id, { completed: true }) });
  out.push(f.archived
    ? { label: 'Unarchive', icon: 'book', run: () => setFlags(it.id, { archived: false }) }
    : { label: 'Archive', icon: 'layers', run: () => setFlags(it.id, { archived: true }) });
  for (const act of APP.items('libraryDocActions', { doc: it })) {
    if (act.id && act.id.startsWith('shelves-')) continue;
    out.push({ label: act.label, icon: act.icon, run: () => act.run({ doc: it }) });
  }
  out.push({ label: 'Remove from library', icon: 'trash', run: () => removeDocs([it.id]) });
  return out;
}

function paintList() {
  const view = document.getElementById('library');
  if (!view) return;
  if (!active()) {
    view.classList.remove('is-sh-filtering');
    if (listEl) listEl.remove();
    if (noteEl) { noteEl.remove(); noteEl = null; }
    const stack = document.getElementById('stack');
    const count = document.getElementById('shelfCount');
    if (stack && count && S.flagsReady) {
      const n = [...stack.children].filter((li) => !li.hidden).length;
      count.textContent = n ? String(n) : '';
    }
    return;
  }
  view.classList.add('is-sh-filtering');
  const stack = document.getElementById('stack');
  if (!stack) return;
  if (!listEl) listEl = H('ol', { class: 'stack sh__list', id: 'shList' });
  if (!listEl.isConnected) stack.after(listEl);

  const shown = S.items.filter((it) => !pending.has(it.id));
  const frag = document.createDocumentFragment();
  for (const it of shown) frag.append(slipFor(it));
  listEl.replaceChildren(frag);
  const count = document.getElementById('shelfCount');
  if (count) count.textContent = String(shown.length);
  if (!shown.length) {
    const why = S.q.trim() ? `Nothing matches “${S.q.trim()}”.`
      : S.filter === 'archived' ? 'Nothing archived.'
        : S.filter === 'finished' ? 'Nothing finished yet.'
          : S.filter === 'progress' ? 'Nothing in progress.'
            : 'Nothing here yet.';
    listEl.append(H('li', { class: 'sh-empty' }, H('p', { class: 'muted', text: why }),
      H('button', { class: 'key chip', type: 'button', onclick: clearAll }, 'Show everything')));
  }
}

function clearAll() {
  S.q = ''; S.sort = 'recent'; S.kind = ''; S.filter = 'all'; S.collection = ''; S.select = false; S.sel.clear();
  if (parts.q) parts.q.value = '';
  paint(); load().catch(() => {});
}

// Hide archived documents from the core list and mark finished ones there too.
function decorate() {
  const stack = document.getElementById('stack');
  if (!stack || !S.flagsReady) return;
  let visible = 0;
  for (const li of stack.children) {
    const id = li.dataset && li.dataset.id;
    if (!id) continue;
    const f = flagOf(id);
    if (f.archived) { li.hidden = true; continue; }
    visible++;
    const end = li.querySelector('.slip__end');
    if (f.completed && end && !end.querySelector('.sh-tag')) {
      end.insertBefore(tag('Finished'), end.lastElementChild || null);
    }
  }
  const count = document.getElementById('shelfCount');
  if (count && !active()) count.textContent = visible ? String(visible) : '';
  const shelf = stack.closest('.shelf');
  if (shelf) {
    if (!noteEl) noteEl = H('p', { class: 'small muted sh-note' });
    if (visible === 0 && stack.children.length) {
      noteEl.replaceChildren(document.createTextNode('Everything here is archived. '));
      const b = H('button', { class: 'key chip', type: 'button', text: 'Show archived' });
      b.addEventListener('click', () => { S.filter = 'archived'; paint(); load().catch(() => {}); });
      noteEl.append(b);
      if (!noteEl.isConnected) shelf.append(noteEl);
    } else if (noteEl.isConnected) noteEl.remove();
  }
}

// ---------------------------------------------------------------- mutations

async function setFlags(doc, patch) {
  try {
    const r = await APP.api.post(`${API}/flags`, { doc, ...patch });
    S.flags.set(doc, r);
    const t = titleOf(doc);
    if ('completed' in patch) TOAST(patch.completed ? `“${t}” marked finished` : `“${t}” is not finished`);
    if ('archived' in patch) TOAST(patch.archived ? `“${t}” archived` : `“${t}” back in the library`);
    afterChange();
  } catch (e) { TOAST(e.message); }
}

async function archiveDocs(ids) {
  if (!ids.length) return;
  try {
    for (const id of ids) S.flags.set(id, await APP.api.post(`${API}/flags`, { doc: id, archived: true }));
    S.sel.clear();
    TOAST(ids.length > 1 ? `${ids.length} documents archived` : `“${titleOf(ids[0])}” archived`);
    afterChange();
  } catch (e) { TOAST(e.message); }
}

function removeDocs(ids) {
  if (!ids.length) return;
  const n = ids.length;
  for (const id of ids) {
    if (pending.has(id)) continue;
    pending.set(id, setTimeout(() => commitDelete(id), 6000));
  }
  S.sel.clear();
  paintList();
  paint();
  TOAST(n > 1 ? `Removed ${n} documents` : `Removed “${titleOf(ids[0])}”`,
    { action: 'Undo', ms: 6000, onAction: undoDelete });
}

function undoDelete() {
  for (const [id, t] of pending) { clearTimeout(t); pending.delete(id); }
  paintList();
  paint();
}

async function commitDelete(id) {
  pending.delete(id);
  try {
    await APP.api.del(`/api/docs/${enc(id)}`);
    S.flags.delete(id); S.members.delete(id);
    S.items = S.items.filter((i) => i.id !== id);
    paintList();
    loadCollections().then(paint).catch(() => {});
    syncCore();
  } catch (e) { TOAST(e.message); }
}

function flushDeletes() {
  for (const [id, t] of pending) { clearTimeout(t); pending.delete(id); commitDelete(id); }
}

// ---------------------------------------------------------------- sheets

function openAddSheet(ids) {
  if (!ids.length) return;
  const title = ids.length > 1 ? `Add ${ids.length} to a collection` : 'Add to a collection';
  const sheet = MAKESHEET('shAddSheet', title);
  if (sheet.head) sheet.head.textContent = title;
  const draw = () => {
    sheet.body.replaceChildren();
    sheet.body.append(H('p', { class: 'small muted', text: ids.length > 1
      ? `${ids.length} documents` : titleOf(ids[0]) }));
    const opts = H('div', { class: 'opts' });
    if (!S.collections.length) opts.append(H('p', { class: 'muted', text: 'No collections yet. Name one below.' }));
    for (const c of S.collections) {
      const all = ids.every((id) => memberOf(id).includes(c.id));
      const b = H('button', { class: 'opt', type: 'button', 'aria-pressed': String(all) },
        ICON(all ? 'check' : 'folder'),
        H('span', {}, H('span', { text: c.name }),
          H('span', { class: 'small muted', text: all ? `In this collection · ${c.count}` : `${c.count} ${c.count === 1 ? 'document' : 'documents'}` })));
      b.addEventListener('click', async () => {
        b.classList.add('is-busy');
        try {
          for (const id of ids) {
            if (all) await APP.api.del(`${API}/collections/${enc(c.id)}/docs/${enc(id)}`);
            else await APP.api.post(`${API}/collections/${enc(c.id)}/docs`, { doc: id });
          }
          await Promise.all([loadCollections(), loadFlags()]);
          paint(); draw();
          load().catch(() => {});
          TOAST(all ? `Removed from “${c.name}”` : `Added to “${c.name}”`);
        } catch (e) { TOAST(e.message); b.classList.remove('is-busy'); }
      });
      opts.append(b);
    }
    sheet.body.append(opts);

    const input = H('input', { class: 'well', type: 'text', placeholder: 'New collection', 'aria-label': 'New collection name', maxlength: 60 });
    const form = H('form', { class: 'sh__new' }, input,
      H('button', { class: 'key key--ink', type: 'submit', text: 'Create and add' }));
    form.addEventListener('submit', async (e) => {
      e.preventDefault();
      const name = input.value.trim();
      if (!name) { input.focus(); return; }
      try {
        const c = await APP.api.post(`${API}/collections`, { name });
        for (const id of ids) await APP.api.post(`${API}/collections/${enc(c.id)}/docs`, { doc: id });
        await Promise.all([loadCollections(), loadFlags()]);
        input.value = '';
        paint(); draw();
        load().catch(() => {});
        TOAST(`Added to “${c.name}”`);
      } catch (err) { TOAST(err.message); }
    });
    sheet.body.append(form);
    const done = H('button', { class: 'key key--ink key--wide', type: 'button', text: 'Done' });
    done.addEventListener('click', () => { sheet.el.close(); afterChange(); });
    sheet.body.append(done);
  };
  draw();
  OPENSHEET(sheet.el);
}

function openCollectionsSheet(focusNew = false) {
  const sheet = MAKESHEET('shColsSheet', 'Collections');
  const draw = () => {
    sheet.body.replaceChildren();
    sheet.body.append(H('p', { class: 'small muted', text: 'Collections are shelves inside your library. Removing one keeps its documents.' }));

    const input = H('input', { class: 'well', type: 'text', placeholder: 'New collection', 'aria-label': 'New collection name', maxlength: 60 });
    const form = H('form', { class: 'sh__new' }, input,
      H('button', { class: 'key key--ink', type: 'submit', text: 'Create' }));
    form.addEventListener('submit', async (e) => {
      e.preventDefault();
      const name = input.value.trim();
      if (!name) { input.focus(); return; }
      try {
        await APP.api.post(`${API}/collections`, { name });
        input.value = '';
        await loadCollections(); paint(); draw();
        TOAST(`“${name}” created`);
      } catch (err) { TOAST(err.message); }
    });
    sheet.body.append(form);

    const rows = H('div', { class: 'sh-crows' });
    if (!S.collections.length) rows.append(H('p', { class: 'muted', text: 'No collections yet.' }));
    for (const c of S.collections) {
      const name = H('input', { class: 'well', type: 'text', value: c.name, 'aria-label': `Name of ${c.name}`, maxlength: 60 });
      const save = H('button', { class: 'key key--icon', type: 'button', title: `Save the name of ${c.name}`,
        'aria-label': `Save the name of ${c.name}` }, ICON('check'));
      const del = H('button', { class: 'key key--icon sh-danger', type: 'button', title: `Delete ${c.name}`,
        'aria-label': `Delete ${c.name}` }, ICON('trash'));
      const row = H('div', { class: 'sh-crow' }, name, save, del);
      const commit = async () => {
        const value = name.value.trim();
        if (!value || value === c.name) { name.value = c.name; return; }
        try {
          await APP.api.patch(`${API}/collections/${enc(c.id)}`, { name: value });
          await loadCollections(); paint(); draw();
          TOAST('Renamed');
        } catch (e) { TOAST(e.message); }
      };
      save.addEventListener('click', commit);
      name.addEventListener('keydown', (e) => { if (e.key === 'Enter') { e.preventDefault(); commit(); } });
      del.addEventListener('click', async () => {
        try {
          await APP.api.del(`${API}/collections/${enc(c.id)}`);
          if (S.collection === c.id) S.collection = '';
          await Promise.all([loadCollections(), loadFlags()]);
          paint(); load().catch(() => {}); draw();
          TOAST(`“${c.name}” deleted`);
        } catch (e) { TOAST(e.message); }
      });
      rows.append(row);
    }
    sheet.body.append(rows);

    const done = H('button', { class: 'key key--wide', type: 'button', text: 'Done' });
    done.addEventListener('click', () => { sheet.el.close(); load().catch(() => {}); });
    sheet.body.append(done);
    if (focusNew) input.focus();
  };
  draw();
  OPENSHEET(sheet.el);
}

// ---------------------------------------------------------------- the Stats page

async function statsView(box) {
  box.replaceChildren(H('p', { class: 'small muted' }, H('span', { class: 'spin' }), ' Counting'));
  let s;
  try { s = await APP.api.get(`${API}/stats`); } catch (e) { box.replaceChildren(H('p', { class: 'import__err small', text: e.message })); return; }

  const week = s.week || [];
  const max = Math.max(1, ...week.map((d) => d.seconds));
  const chart = H('div', { class: 'sh-chart', role: 'img',
    'aria-label': `Listening this week: ${week.map((d) => `${d.label} ${fmtSec(d.seconds)}`).join(', ')}` });
  for (const d of week) {
    const fill = H('i');
    fill.style.height = d.seconds ? `${Math.max(3, Math.round(100 * d.seconds / max))}%` : '0';
    const col = H('div', { class: 'sh-col' },
      H('span', { class: 'sh-val small tnum', text: d.seconds ? fmtSec(d.seconds) : '' }),
      H('div', { class: 'sh-track' }, fill),
      H('span', { class: 'sh-day small muted', text: d.label }));
    if (d.day === week[week.length - 1].day) col.classList.add('is-today');
    chart.append(col);
  }

  const figures = H('div', { class: 'sh-figures' },
    figure(fmtSec(s.total_seconds), 'Listened in all'),
    figure(s.streak ? `${s.streak} ${s.streak === 1 ? 'day' : 'days'}` : 'No streak', 'Streak'),
    figure(String(s.finished), s.finished === 1 ? 'Finished book' : 'Finished books'),
    figure(fmtSec(s.week_seconds), 'This week'));

  const top = H('ol', { class: 'sh-list' });
  for (const t of s.top || []) {
    top.append(H('li', {}, H('span', { class: 'sh-list__t', text: t.title || 'Untitled' }),
      H('span', { class: 'small muted', text: t.author || '' }),
      H('span', { class: 'sh-list__v small tnum', text: fmtSec(t.seconds) })));
  }
  if (!top.children.length) top.append(H('li', { class: 'small muted', text: 'Nothing listened yet.' }));

  const done = H('ol', { class: 'sh-list' });
  for (const f of s.finished_docs || []) {
    done.append(H('li', {}, H('span', { class: 'sh-list__t', text: f.title || 'Untitled' }),
      H('span', { class: 'small muted', text: '' }),
      H('span', { class: 'sh-list__v small muted', text: shortDate(f.completed_at) })));
  }
  if (!done.children.length) done.append(H('li', { class: 'small muted', text: 'Mark a document finished from its menu.' }));

  box.replaceChildren(H('section', { class: 'sh-stats' },
    H('h2', { class: 'h2' }, 'Listening', H('span', { class: 'muted', text: `${s.docs} documents` })),
    H('p', { class: 'small muted sh-lede', text: s.total_seconds
      ? `That is ${fmtSec(s.today_seconds)} today.` : 'Play something and it counts here.' }),
    figures,
    H('h3', { class: 'h3', text: 'This week' }),
    chart,
    H('h3', { class: 'h3', text: 'Most listened' }),
    top,
    H('h3', { class: 'h3', text: 'Finished' }),
    done));
}

function figure(big, label) {
  return H('div', { class: 'sh-fig' }, H('b', { text: big }), H('span', { class: 'small muted', text: label }));
}

// ---------------------------------------------------------------- listening clock

const clock = { doc: null, at: 0, timer: 0 };

function send(doc, seconds, keepalive) {
  if (!doc || seconds < 1) return;
  APP.api.post(`${API}/listen`, { doc, seconds: Math.round(seconds * 10) / 10 },
    keepalive ? { keepalive: true } : undefined).catch(() => {});
}

function flush(keepalive = false) {
  if (!clock.doc) return;
  const now = performance.now();
  const seconds = (now - clock.at) / 1000;
  clock.at = now;
  send(clock.doc, seconds, keepalive);
}

function stopClock(keepalive = false) {
  if (!clock.doc) return;
  clearInterval(clock.timer);
  clock.timer = 0;
  flush(keepalive);
  clock.doc = null;
}

function startClock() {
  const p = APP.player;
  if (!p || !p.docId) return;
  if (clock.doc && clock.doc !== p.docId) stopClock();
  if (clock.doc === p.docId) return;
  clock.doc = p.docId;
  clock.at = performance.now();
  clock.timer = setInterval(() => {
    if (!APP.player || APP.player.state !== 'playing') { stopClock(); return; }
    flush();
  }, 30000);
}

function wireListening() {
  const p = APP.player;
  if (!p) return;
  p.addEventListener('state', (e) => {
    const s = e.detail.state;
    if (s === 'playing') startClock();
    else if (s === 'paused' || s === 'error') stopClock();
    // "loading" between segments is still listening; the 30 s tick flushes the clock.
  });
  p.addEventListener('paused', () => stopClock());
  p.addEventListener('finished', () => stopClock());
  addEventListener('pagehide', () => stopClock(true));
  document.addEventListener('visibilitychange', () => {
    // Audio keeps playing in a background tab, so keep the clock running; just persist what we have
    // (a hidden tab throttles the 30 s tick, and the page may be closed without another event).
    if (document.visibilityState === 'hidden') flush(true);
    else if (APP.player && APP.player.state === 'playing') startClock();
  });
}

// ---------------------------------------------------------------- init

export default function init(host) {
  APP = host;
  H = host.ui.h; ICON = host.ui.icon; TOAST = host.ui.toast; COVER = host.ui.cover;
  BYLINE = host.ui.byline; MAKESHEET = host.ui.makeSheet; POPOVER = host.ui.popover;
  OPENSHEET = host.ui.openSheet;

  // Rows in every library item's menu.
  host.add('libraryDocActions', {
    id: 'shelves-add', label: 'Add to collection', icon: 'folder', order: 10,
    when: ({ doc }) => !!doc, run: ({ doc }) => openAddSheet([doc.id]),
  });
  host.add('libraryDocActions', {
    id: 'shelves-finish', label: 'Mark finished', icon: 'check', order: 11,
    when: ({ doc }) => !!doc && !flagOf(doc.id).completed,
    run: ({ doc }) => setFlags(doc.id, { completed: true }),
  });
  host.add('libraryDocActions', {
    id: 'shelves-unfinish', label: 'Mark not finished', icon: 'minus', order: 11,
    when: ({ doc }) => !!doc && flagOf(doc.id).completed,
    run: ({ doc }) => setFlags(doc.id, { completed: false }),
  });
  host.add('libraryDocActions', {
    id: 'shelves-archive', label: 'Archive', icon: 'layers', order: 12,
    when: ({ doc }) => !!doc && !flagOf(doc.id).archived,
    run: ({ doc }) => setFlags(doc.id, { archived: true }),
  });
  host.add('libraryDocActions', {
    id: 'shelves-unarchive', label: 'Unarchive', icon: 'book', order: 12,
    when: ({ doc }) => !!doc && flagOf(doc.id).archived,
    run: ({ doc }) => setFlags(doc.id, { archived: false }),
  });

  host.add('librarySections', { id: 'shelves', order: 10, render: (box) => build(box) });
  host.add('views', { id: 'stats', title: 'Listening', nav: 'Stats', render: statsView });

  host.bus.addEventListener('library', () => {
    decorate();
    clearTimeout(libTimer);
    libTimer = setTimeout(() => {
      paint();
      if (active()) load().catch(() => {});
    }, 120);
  });
  host.bus.addEventListener('route', () => { if (location.hash.startsWith('#/library')) decorate(); });
  addEventListener('pagehide', flushDeletes);

  wireListening();
  Promise.all([loadFlags(), loadCollections()])
    .then(() => { decorate(); paint(); })
    .catch((e) => TOAST(`Shelves: ${e.message}`));
}
