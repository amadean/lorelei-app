// Sources: one import path for the places ElevenReader reads, and followed feeds that keep arriving.
//
// The sheet detects the site as you type, shows what will happen, and only then imports. Feeds can be
// followed, and a block above the library lists them with refresh and unfollow. Discover lists every
// supported site with an example and a plain marker when this server is refused.
import { enc } from '../util.js';

const API = '/api/sources';
const NOVEL = new Set(['royalroad', 'fanfiction', 'wattpad']);
const MAX = 60;

let APP, H, ICON, TOAST, MAKESHEET, OPENSHEET;
let feedsNode = null;

const short = (url) => {
  try {
    const u = new URL(url);
    const path = u.pathname.replace(/\/$/, '');
    const shown = path.length > 48 ? `${path.slice(0, 45)}…` : path;
    return `${u.host}${shown}`;
  } catch { return url; }
};
const dateOf = (ts) => (ts ? new Date(ts * 1000).toLocaleDateString(undefined, { day: 'numeric', month: 'short' }) : 'not yet');

// ---------------------------------------------------------------- the import sheet

function openImport(prefill = '') {
  const sheet = MAKESHEET('sourcesSheet', 'Web novel or feed');
  const st = { url: prefill, src: null, blocked: false, message: '', chapters: 0, mode: 'digest',
    follow: false, busy: false, done: '', timer: 0, debounce: 0, seq: 0 };
  sheet.body.replaceChildren();
  sheet.el.addEventListener('close', () => { clearTimeout(st.timer); clearTimeout(st.debounce); }, { once: true });

  const input = H('input', { class: 'well', type: 'url', value: prefill, placeholder: 'https://',
    'aria-label': 'Link to import' });
  const form = H('form', { class: 'src-form' }, input);
  const detected = H('p', { class: 'small muted src-detect', role: 'status' });
  const flag = H('p', { class: 'small src-flag', hidden: true });
  const chapters = H('input', { class: 'well src-num', type: 'number', min: '1', max: String(MAX), value: '60',
    'aria-label': 'Chapters to import' });
  const chaptersLabel = H('span', { text: 'Chapters' });
  const chaptersField = H('label', { class: 'field src-field', hidden: true }, chaptersLabel, chapters);
  const mode = H('select', { class: 'well', 'aria-label': 'Feed mode' },
    H('option', { value: 'digest', text: 'One document, items as chapters' }),
    H('option', { value: 'items', text: 'One document per new item' }));
  const modeField = H('label', { class: 'field src-field', hidden: true },
    H('span', { text: 'Each refresh' }), mode);
  const follow = H('input', { type: 'checkbox' });
  const followRow = H('label', { class: 'check src-check', hidden: true }, follow,
    H('span', {}, H('span', { text: 'Follow this feed' }),
      H('span', { class: 'small muted', text: 'Keep importing new items every six hours' })));
  const options = H('div', { class: 'src-opts' }, chaptersField, modeField, followRow);
  const go = H('button', { class: 'key key--ink key--wide', type: 'button', text: 'Import' });
  const bar = H('i');
  bar.style.width = '2%';
  const job = H('div', { class: 'job', hidden: true },
    H('p', { class: 'small muted', text: 'Starting' }),
    H('div', { class: 'line', role: 'progressbar', 'aria-valuemin': 0, 'aria-valuemax': 100 }, bar));
  const err = H('p', { class: 'import__err small', role: 'alert', hidden: true });
  const retry = H('button', { class: 'key chip', type: 'button', hidden: true, text: 'Try this site again' });

  const paint = () => {
    const src = st.src;
    detected.textContent = !st.url ? 'Paste a link to see where it comes from.'
      : src ? `${src.name} · ${src.note}` : 'Looking at that link';
    flag.hidden = !st.blocked;
    flag.textContent = st.blocked ? st.message : '';
    retry.hidden = !(st.blocked && src && src.id !== 'web');
    const canChapter = !!src && (NOVEL.has(src.id) || src.id === 'feed');
    chaptersField.hidden = !canChapter;
    chaptersLabel.textContent = src && src.id === 'feed' ? 'Items' : 'Chapters';
    chapters.max = String(MAX);
    modeField.hidden = !(src && src.id === 'feed');
    followRow.hidden = !(src && src.id === 'feed');
    go.disabled = st.busy || !st.url || st.blocked || !src;
    go.textContent = st.busy ? 'Importing' : st.done ? 'Import again' : 'Import';
    options.hidden = !src;
  };

  const setJob = (detail, fraction) => {
    job.hidden = false;
    job.querySelector('p').textContent = detail || 'Working';
    job.querySelector('i').style.width = `${Math.max(2, Math.round((fraction || 0) * 100))}%`;
    job.querySelector('.line').setAttribute('aria-valuenow', String(Math.round((fraction || 0) * 100)));
  };
  const fail = (message) => { err.textContent = message; err.hidden = false; job.hidden = true; go.disabled = false; st.busy = false; };

  const finish = (docId) => {
    st.busy = false;
    st.done = docId;
    job.hidden = true;
    err.hidden = true;
    paint();
    TOAST('Added to your library', { action: 'Open', onAction: () => {
      sheet.el.close();
      location.hash = `#/read/${enc(docId)}`;
    } });
    const open = H('button', { class: 'key key--ink key--wide', type: 'button', text: 'Open it' });
    open.addEventListener('click', () => { sheet.el.close(); location.hash = `#/read/${enc(docId)}`; });
    sheet.body.append(open);
    window.dispatchEvent(new HashChangeEvent('hashchange'));
  };

  const poll = async (jobId) => {
    let j;
    try { j = await APP.api.get(`/api/jobs/${enc(jobId)}`); }
    catch (e) { fail(e.message); return; }
    if (j.status === 'done') { finish(String(j.result || '')); return; }
    if (j.status === 'error') { fail(j.detail || 'That import did not finish.'); return; }
    setJob(j.detail, j.progress);
    st.timer = setTimeout(() => poll(jobId), 700);
  };

  const look = async () => {
    const my = ++st.seq;
    st.src = null; st.blocked = false; st.message = '';
    err.hidden = true;
    if (!st.url) { paint(); return; }
    paint();
    let d;
    try { d = await APP.api.get(`${API}/detect?url=${enc(st.url)}`); }
    catch (e) {
      if (my !== st.seq) return;
      detected.textContent = '';
      err.textContent = e.message; err.hidden = false;
      paint();
      return;
    }
    if (my !== st.seq) return;
    st.src = d.source;
    st.blocked = !!d.blocked;
    st.message = d.message || '';
    st.chapters = d.source.id === 'feed' ? 10 : NOVEL.has(d.source.id) ? MAX : 0;
    chapters.value = String(st.chapters || MAX);
    paint();
  };

  input.addEventListener('input', () => {
    st.url = input.value.trim();
    clearTimeout(st.debounce);
    st.debounce = setTimeout(look, 350);
  });
  form.addEventListener('submit', (e) => { e.preventDefault(); st.url = input.value.trim(); look(); });

  retry.addEventListener('click', async () => {
    if (!st.src) return;
    try {
      const r = await APP.api.post(`${API}/retry`, { id: st.src.id });
      TOAST(r.blocked ? 'Still refused' : 'That site is worth another try');
      look();
    } catch (e) { TOAST(e.message); }
  });

  const submit = go;
  submit.addEventListener('click', async () => {
    if (st.busy || !st.url) return;
    st.busy = true; st.done = ''; err.hidden = true;
    paint(); setJob('Starting', 0.03);
    const n = Math.max(0, Math.min(MAX, parseInt(chapters.value, 10) || 0));
    try {
      if (st.src && st.src.id === 'feed' && follow.checked) {
        try { await APP.api.post(`${API}/feeds`, { url: st.url, mode: mode.value }); }
        catch (e) { if (e.status !== 409) throw e; }
      }
      const r = await APP.api.post(`${API}/import`, { url: st.url, chapters: n, mode: mode.value });
      poll(r.job);
    } catch (e) {
      fail(e.message);
    }
  });

  sheet.body.append(form, detected, flag, options, submit, retry, job, err);
  paint();
  OPENSHEET(sheet.el);
  if (prefill) { input.focus(); look(); }
}

// ---------------------------------------------------------------- followed feeds

function feedRow(f, repaint) {
  const refresh = H('button', { class: 'key key--icon', type: 'button', 'aria-label': `Refresh ${f.title || f.url}` }, ICON('retry'));
  const unfollow = H('button', { class: 'key key--icon', type: 'button', 'aria-label': `Unfollow ${f.title || f.url}` }, ICON('trash'));
  const state = H('p', { class: 'small muted', text: `Checked ${dateOf(f.last_seen)}` });
  refresh.addEventListener('click', async () => {
    refresh.disabled = true;
    try {
      const r = await APP.api.post(`${API}/feeds/refresh`, { url: f.url });
      const done = await waitJob(r.job, (detail) => { state.textContent = detail; });
      state.textContent = done;
      TOAST(done);
      window.dispatchEvent(new HashChangeEvent('hashchange'));
      repaint();
    } catch (e) { TOAST(e.message); state.textContent = e.message; refresh.disabled = false; }
  });
  unfollow.addEventListener('click', async () => {
    try {
      await APP.api.del(`${API}/feeds?url=${enc(f.url)}`);
      TOAST(`Unfollowed ${f.title || short(f.url)}`);
      repaint();
    } catch (e) { TOAST(e.message); }
  });
  return H('div', { class: 'src-row', dataset: { feed: f.url } },
    H('div', { class: 'src-main' },
      H('p', { class: 'src-name', text: f.title || short(f.url) }),
      H('p', { class: 'small muted src-url', text: short(f.url) }),
      state),
    H('div', { class: 'src-actions' }, refresh, unfollow));
}

async function waitJob(jobId, onDetail) {
  for (let i = 0; i < 120; i++) {
    const j = await APP.api.get(`/api/jobs/${enc(jobId)}`);
    if (j.status === 'done') return String(j.result || 'Done');
    if (j.status === 'error') throw new Error(j.detail || 'That refresh failed.');
    if (onDetail) onDetail(j.detail || 'Working');
    await new Promise((r) => setTimeout(r, 700));
  }
  throw new Error('That took too long.');
}

async function renderFeeds(box) {
  let feeds = [];
  try { feeds = (await APP.api.get(`${API}/feeds`)).feeds || []; }
  catch { box.replaceChildren(); return; }
  box.replaceChildren();
  if (!feeds.length) {
    if (feedsNode && feedsNode.isConnected) feedsNode.remove();
    feedsNode = null;
    return;
  }
  const list = H('div', { class: 'src-list' });
  const repaint = () => { renderFeeds(box).catch(() => {}); };
  for (const f of feeds) list.append(feedRow(f, repaint));
  const refreshAll = H('button', { class: 'key chip', type: 'button' }, ICON('retry'), H('span', { text: 'Refresh all' }));
  refreshAll.addEventListener('click', async () => {
    refreshAll.disabled = true;
    try {
      const r = await APP.api.post(`${API}/feeds/refresh`, {});
      const done = await waitJob(r.job);
      TOAST(done);
      window.dispatchEvent(new HashChangeEvent('hashchange'));
      repaint();
    } catch (e) { TOAST(e.message); refreshAll.disabled = false; }
  });
  const section = H('section', { class: 'src src-feeds', 'aria-label': 'Followed feeds' },
    H('div', { class: 'src-head' },
      H('h2', { class: 'h2' }, 'Feeds', H('span', { class: 'muted', text: `${feeds.length} followed` })),
      refreshAll),
    H('p', { class: 'small muted', text: 'Followed feeds refresh themselves every six hours.' }),
    list);
  if (feedsNode && feedsNode.isConnected) feedsNode.remove();
  feedsNode = section;
  // The library grid leaves the slot below the shelf, so the block goes at the top of the shelf column.
  const stack = document.getElementById('stack');
  const shelf = stack && stack.closest('.shelf');
  if (shelf) shelf.insertBefore(section, shelf.firstChild);
  else box.append(section);
}

// ---------------------------------------------------------------- supported sources

async function renderSupported(box) {
  let d;
  try { d = await APP.api.get(`${API}/supported`); } catch { box.replaceChildren(); return; }
  const rows = H('div', { class: 'src-list' });
  for (const s of d.sources || []) {
    if (s.id === 'web') continue;
    const use = H('button', { class: 'key chip', type: 'button', text: s.blocked ? 'Recheck' : 'Import' });
    use.addEventListener('click', async () => {
      if (s.blocked) {
        try {
          const r = await APP.api.post(`${API}/retry`, { id: s.id });
          if (r.blocked) { TOAST(`${s.name} is still refused`); return; }
        } catch (e) { TOAST(e.message); return; }
      }
      openImport(s.example);
    });
    const exLink = H('a', { class: 'small src-ex', href: s.example, target: '_blank', rel: 'noopener noreferrer', text: short(s.example) });
    if (window.LoreleiBridge && typeof window.LoreleiBridge.openExternal === 'function') {
      exLink.addEventListener('click', (e) => {
        e.preventDefault();
        window.LoreleiBridge.openExternal(s.example).catch(() => {});
      });
    }
    rows.append(H('div', { class: 'src-row', dataset: { source: s.id } },
      H('div', { class: 'src-main' },
        H('p', { class: 'src-name' }, s.name, s.blocked ? H('span', { class: 'src-flag', text: 'Blocked from this server' }) : null),
        H('p', { class: 'small muted src-note', text: s.note }),
        exLink,
        s.id === 'substack' && s.detail ? H('p', { class: 'small muted src-note', text: s.detail }) : null),
      H('div', { class: 'src-actions' }, use)));
  }
  const blocked = (d.sources || []).filter((s) => s.blocked && s.id !== 'web');
  box.replaceChildren(H('section', { class: 'src', 'aria-label': 'Sources' },
    H('h2', { class: 'h2' }, 'More places to import', blocked.length ? H('span', { class: 'muted', text: `${blocked.length} blocked` }) : null),
    H('p', { class: 'small muted', text: 'Novels arrive a few chapters at a time; feeds can be followed from the import sheet.' }),
    rows));
}

// ---------------------------------------------------------------- import more

async function importMore(doc) {
  try {
    const r = await APP.api.post(`${API}/more`, { doc: doc.id });
    const done = await waitJob(r.job);
    if (APP.store && APP.store.forgetDoc) APP.store.forgetDoc(doc.id);
    const added = Math.max(0, Math.min(MAX, r.total - r.next));
    TOAST(`${added} chapter${added === 1 ? '' : 's'} added. Reopen the document to read them.`);
    void done;
  } catch (e) { TOAST(e.message); }
}

// ---------------------------------------------------------------- init

export default function init(host) {
  APP = host;
  H = host.ui.h; ICON = host.ui.icon; TOAST = host.ui.toast;
  MAKESHEET = host.ui.makeSheet; OPENSHEET = host.ui.openSheet;

  host.add('importButtons', {
    id: 'sources', label: 'Web novel or feed', icon: 'rss', order: 10, run: () => openImport(),
  });

  host.add('librarySections', { id: 'sources-feeds', order: 20, render: (box) => renderFeeds(box) });
  host.add('discoverSections', { id: 'sources-supported', order: 10, render: (box) => renderSupported(box) });

  host.add('docActions', {
    id: 'sources-more', label: 'Import more chapters', icon: 'plus', order: 30,
    sub: 'Continue this web novel',
    when: ({ doc }) => {
      const s = (doc && doc.extra && doc.extra.sources) || null;
      return !!(s && s.kind === 'webnovel' && (s.next || 0) < (s.total || 0));
    },
    run: ({ doc }) => importMore(doc),
  });
}
