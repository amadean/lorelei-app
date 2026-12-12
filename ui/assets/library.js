// Library (continue card, stack, import, delete with undo) and Discover.
import { $, h, icon, api, enc, cover, tcover, byline, kindIcon, docLeft, fmtMin, pct, toast } from './util.js';
import { S, getDoc, forgetDoc, go } from './store.js';
import { host, emit, popover } from './host.js';
import * as offline from './offline.js';

const pendingDelete = new Map();

export async function loadLibrary() {
  if (!navigator.onLine) {
    try { S.library = JSON.parse(localStorage.getItem('lorelei:library') || '[]'); } catch { S.library = []; }
    renderLibrary();
    return;
  }
  try {
    const d = await api.get('/api/library');
    S.library = (d && d.items) || [];
    try { localStorage.setItem('lorelei:library', JSON.stringify(S.library)); } catch { /* private mode */ }
  } catch (e) {
    let cached = [];
    try { cached = JSON.parse(localStorage.getItem('lorelei:library') || '[]'); } catch { cached = []; }
    if (!cached.length) {
      $('#stack').replaceChildren(h('li', { class: 'import__err small', text: e.message }));
      return;
    }
    S.library = cached;
  }
  renderLibrary();
}

export function renderLibrary() {
  const items = S.library.filter((d) => !pendingDelete.has(d.id));
  $('#library').classList.toggle('is-empty', !items.length);
  $('#empty').hidden = items.length > 0;
  $('#shelfCount').textContent = items.length ? String(items.length) : '';
  const frag = document.createDocumentFragment();
  for (const doc of items) frag.append(slipFor(doc));
  $('#stack').replaceChildren(frag);
  renderResume(items);
  emit('library', { items });
}

function bar(progress) {
  const i = h('i'); i.style.width = pct(progress);
  return h('div', { class: 'line', role: 'progressbar', 'aria-label': 'Listened', 'aria-valuemin': 0, 'aria-valuemax': 100, 'aria-valuenow': Math.floor((progress || 0) * 100) }, i);
}

function slipFor(doc) {
  const left = docLeft(doc);
  const acts = host.items('libraryDocActions', { doc });
  const del = acts.length
    ? h('button', { class: 'key slip__del', type: 'button', 'aria-label': `Actions for ${doc.title}`, 'aria-haspopup': 'menu', onclick: (e) => {
      e.stopPropagation();
      popover(e.currentTarget, [...acts.map((it) => ({ label: it.label, icon: it.icon, run: () => it.run({ doc }) })),
        { label: 'Remove from library', icon: 'trash', run: () => removeDoc(doc) }], { label: `Actions for ${doc.title}` });
    } }, icon('dots'))
    : h('button', { class: 'key slip__del', type: 'button', 'aria-label': `Remove ${doc.title}`, onclick: (e) => { e.stopPropagation(); removeDoc(doc); } }, icon('trash'));
  return h('li', { class: 'slip', dataset: { id: doc.id } },
    h('button', { class: 'slip__btn', type: 'button', 'aria-label': `Open ${doc.title}`, onclick: () => go(doc.id) }),
    cover(doc),
    h('div', { class: 'slip__body' },
      h('p', { class: 'slip__title', text: doc.title || 'Untitled' }),
      h('p', { class: 'slip__by' }, icon(kindIcon(doc.kind)), h('span', { text: byline(doc) }),
        offline.has(doc.id) ? h('span', { class: 'slip__off', title: 'Saved for offline' }, icon('download'), 'Offline') : null),
      bar(doc.progress),
      h('p', { class: 'slip__meta small muted', text: `${left.big} · ${left.small}` })),
    h('div', { class: 'slip__end' }, h('p', { class: 'slip__left' }, h('b', { text: left.big }), left.small), del));
}

let resumeSeq = 0;
async function renderResume(items) {
  const seq = ++resumeSeq;
  const wrap = $('#resumeWrap'), box = $('#resume');
  const pick = items.find((d) => (d.progress || 0) < 0.995 && ((d.position && d.position.updated) || d.opened));
  if (!pick) { wrap.hidden = true; box.replaceChildren(); return; }
  wrap.hidden = false;
  const started = (pick.progress || 0) > 0 || (pick.position && pick.position.seg > 0);
  const quote = h('p', { class: 'hold__quote' }); quote.hidden = true;
  box.replaceChildren(
    h('h2', { class: 'h2', text: 'Continue' }),
    h('article', { class: 'hold' },
      h('div', { class: 'hold__top' }, cover(pick),
        h('div', { class: 'hold__meta' },
          h('p', { class: 'hold__title', text: pick.title || 'Untitled' }),
          h('p', { class: 'small muted', text: byline(pick) }))),
      quote,
      h('div', { class: 'hold__where' },
        h('span', { text: started ? `${pct(pick.progress)} listened` : 'Not started' }),
        h('span', { text: `${fmtMin(pick.minutes_left)} left` })),
      bar(pick.progress),
      h('a', { class: 'key key--ink key--wide hold__go', href: pick.kind === 'audiobook' ? `#/x/listen/${enc(pick.id)}` : `#/read/${enc(pick.id)}` }, icon('play', 'ico ico--fill'), h('span', { text: started ? 'Resume' : 'Start listening' }))));
  box.firstChild.style.marginBottom = '18px';
  try {
    const d = await getDoc(pick.id);
    if (seq !== resumeSeq || !quote.isConnected) return;
    const s = d.segments[(pick.position && pick.position.seg) || 0];
    if (s && d.paras[s.para]) {
      quote.textContent = `“${d.paras[s.para].text.slice(s.o, s.o + s.n).trim()}”`;
      quote.hidden = false;
    }
  } catch { /* quote is optional */ }
}

// ---------- delete with undo ----------
function removeDoc(doc) {
  const timer = setTimeout(() => commitDelete(doc.id), 6000);
  pendingDelete.set(doc.id, timer);
  renderLibrary();
  toast(`Removed “${doc.title}”`, { action: 'Undo', ms: 6000, onAction: () => { clearTimeout(timer); pendingDelete.delete(doc.id); renderLibrary(); } });
}
async function commitDelete(id, keepalive = false) {
  pendingDelete.delete(id);
  try {
    await api.del(`/api/docs/${enc(id)}`, keepalive ? { keepalive: true } : undefined);
    S.library = S.library.filter((d) => d.id !== id);
    forgetDoc(id);
  } catch (e) { toast(e.message); loadLibrary(); }
}
export function flushDeletes() { for (const [id, t] of pendingDelete) { clearTimeout(t); commitDelete(id, true); } }

// ---------- import ----------
export async function doImport(fd, label) {
  const busy = $('#importBusy'), err = $('#importErr');
  err.hidden = true; busy.hidden = false;
  $('#importBusyText').textContent = `Adding ${label}`;
  try {
    const doc = await api.post('/api/import', fd);
    await loadLibrary();
    toast(`Added “${doc.title}”`, { action: 'Open', onAction: () => go(doc.id), ms: 6000 });
    return doc;
  } catch (e) {
    err.textContent = e.message; err.hidden = false;
    return null;
  } finally { busy.hidden = true; }
}
export async function importFiles(files) {
  for (const f of files) { const fd = new FormData(); fd.append('file', f, f.name); await doImport(fd, f.name); }
}

export function wireImport() {
  const forms = { link: $('#linkForm'), paste: $('#pasteForm') };
  for (const b of document.querySelectorAll('.js-mode')) {
    b.addEventListener('click', () => {
      const m = b.dataset.mode, open = forms[m].hidden;
      for (const [k, f] of Object.entries(forms)) f.hidden = !(k === m && open);
      for (const x of document.querySelectorAll('.js-mode')) x.setAttribute('aria-expanded', String(x === b && open));
      if (open) (m === 'link' ? $('#linkInput') : $('#pasteText')).focus();
    });
  }
  $('#fileInput').addEventListener('change', async (e) => { const fs = [...e.target.files]; e.target.value = ''; await importFiles(fs); });
  forms.link.addEventListener('submit', async (e) => {
    e.preventDefault();
    const url = $('#linkInput').value.trim(); if (!url) return;
    const fd = new FormData(); fd.append('url', url);
    if (await doImport(fd, 'the link')) { $('#linkInput').value = ''; forms.link.hidden = true; }
  });
  forms.paste.addEventListener('submit', async (e) => {
    e.preventDefault();
    const text = $('#pasteText').value; if (!text.trim()) return;
    const fd = new FormData(); fd.append('text', text);
    const title = $('#pasteTitle').value.trim(); if (title) fd.append('title', title);
    if (await doImport(fd, 'your text')) { $('#pasteText').value = ''; $('#pasteTitle').value = ''; forms.paste.hidden = true; }
  });
}

// ---------- discover ----------
const D = { q: '', page: 1, next: null, loaded: false };
export function showDiscover() { if (!D.loaded) { D.loaded = true; searchDiscover('', 1); } }

async function searchDiscover(q, page) {
  const list = $('#discoverList'), more = $('#discoverMore');
  D.q = q; D.page = page;
  if (page === 1) list.replaceChildren(h('li', { class: 'sheet-msg' }, h('span', { class: 'spin' }), 'Looking for books'));
  more.disabled = true;
  try {
    const d = await api.get(`/api/discover?q=${enc(q)}&page=${page}`);
    if (page === 1) list.replaceChildren();
    for (const b of (d && d.items) || []) list.append(bookSlip(b));
    D.next = d && d.next;
    more.hidden = !D.next;
    if (!list.children.length) list.append(h('li', { class: 'sheet-msg', text: q ? `No free books match “${q}”.` : 'No books to show right now.' }));
  } catch (e) {
    if (page === 1) list.replaceChildren();
    list.append(h('li', { class: 'sheet-msg' }, h('span', { text: e.message }), h('button', { class: 'key chip', type: 'button', onclick: () => searchDiscover(q, page) }, 'Retry')));
  } finally { more.disabled = false; }
}

function inLibrary(gid) {
  const re = new RegExp(`/ebooks/${gid}(\\D|$)`);
  return S.library.find((d) => re.test(d.source || ''));
}
function bookSlip(b) {
  const have = inLibrary(b.gid);
  const end = h('span', { class: 'slip__add' }, have ? icon('check') : icon('plus'), have ? 'In library' : 'Add');
  const li = h('li', { class: 'slip', dataset: { gid: b.gid } },
    h('button', { class: 'slip__btn', type: 'button', 'aria-label': have ? `Open ${b.title}` : `Add ${b.title} and open it` }),
    tcover({ id: `g${b.gid}`, title: b.title, author: b.author, kind: 'gutenberg' }),
    h('div', { class: 'slip__body' }, h('p', { class: 'slip__title', text: b.title }), h('p', { class: 'slip__by' }, h('span', { text: b.author || 'Unknown author' }))),
    end);
  li.firstChild.addEventListener('click', () => (have ? go(have.id) : addBook(b, li, end)));
  return li;
}
async function addBook(b, li, end) {
  const before = [...end.childNodes];
  li.classList.add('is-busy');
  end.replaceChildren(h('span', { class: 'spin' }), 'Adding');
  try {
    const doc = await api.post('/api/discover/add', { gid: b.gid });
    await loadLibrary();
    go(doc.id);
  } catch (e) {
    toast(e.message);
    end.replaceChildren(...before);
  } finally { li.classList.remove('is-busy'); }
}
export function wireDiscover() {
  let t = 0;
  $('#discoverForm').addEventListener('submit', (e) => { e.preventDefault(); clearTimeout(t); searchDiscover($('#discoverQ').value.trim(), 1); });
  $('#discoverQ').addEventListener('input', () => { clearTimeout(t); t = setTimeout(() => searchDiscover($('#discoverQ').value.trim(), 1), 450); });
  $('#discoverMore').addEventListener('click', () => searchDiscover(D.q, typeof D.next === 'number' ? D.next : D.page + 1));
}

// A downloaded document gets an offline mark on its slip; the list refreshes when that changes.
offline.bus.addEventListener('change', () => { if (S.library.length) renderLibrary(); });
