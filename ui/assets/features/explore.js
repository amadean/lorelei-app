// Explore: the free catalogue (genre shelves, Standard Ebooks, LibriVox audiobooks),
// "More like this", and the audiobook player at #/x/listen/<doc>.
//
// Shelves are horizontal rails of real covers, not a grid of cards. Everything is added
// through /api/explore/add, so the same de-duplication the server does (by source url)
// keeps the library free of twins. Audiobooks are ordinary library documents of kind
// "audiobook"; the reader cannot speak them, so opening one redirects to the player.
import { enc } from '../util.js';

const API = '/api/explore';
const SPEEDS = [0.9, 1, 1.1, 1.25, 1.5, 1.75, 2];
const SLEEPS = [0, 15, 30, 45, 60];

let HOST = null;
let LIVE = null;   // the running audiobook player, if any

export default function init(host) {
  HOST = host;
  const { h, icon, toast } = host.ui;

  host.add('discoverSections', { id: 'explore', order: 20, render: (box) => renderDiscover(box) });

  host.add('libraryDocActions', {
    id: 'explore-similar', label: 'More like this', sub: 'Free books near this one', icon: 'layers', order: 40,
    when: ({ doc }) => !!doc,
    run: ({ doc }) => openSimilar(doc).catch((e) => toast(e.message)),
  });
  host.add('libraryDocActions', {
    id: 'explore-listen', label: 'Play audiobook', sub: 'Human narration', icon: 'headphones', order: 10,
    when: ({ doc }) => doc && doc.kind === 'audiobook',
    run: ({ doc }) => { location.hash = `#/x/listen/${enc(doc.id)}`; },
  });

  host.add('views', { id: 'listen', title: 'Listen', render: renderListen });

  // The core opens every library slip in the TTS reader; an audiobook belongs in the player.
  host.bus.addEventListener('opened', (e) => {
    const doc = e.detail && e.detail.doc;
    if (!doc || doc.kind !== 'audiobook') return;
    const want = `#/x/listen/${enc(doc.id)}`;
    if (location.hash !== want) location.hash = want;
  });
  host.bus.addEventListener('route', (e) => {
    if (LIVE && e.detail && e.detail.key !== 'x:listen') LIVE.stop();
  });
  addEventListener('pagehide', () => { if (LIVE) LIVE.save(); });
}

// ---------------------------------------------------------------- small pieces

function coverSrc(src) {
  if (!src) return '';
  // The app's web view loads the catalogues' own https covers (CSP img-src lists them);
  // nothing needs proxying through /api/explore/cover here.
  return src;
}

function coverImg(item, cls = 'xp-cover') {
  const { h, tcover } = HOST.ui;
  if (!item.cover) return tcover({ id: item.id, title: item.title, author: item.author, kind: 'gutenberg' }, cls);
  const img = h('img', { class: cls, src: coverSrc(item.cover), alt: `Cover of ${item.title || 'this book'}`,
    referrerpolicy: 'no-referrer', loading: 'lazy', decoding: 'async' });
  img.addEventListener('error', () => {
    img.replaceWith(tcover({ id: item.id, title: item.title, author: item.author, kind: 'gutenberg' }, cls));
  }, { once: true });
  return img;
}

function byline(item) {
  const bits = [item.author || 'Unknown author'];
  if (item.source === 'librivox') bits.push('Audiobook');
  return bits.join(' · ');
}

function inLibrary(item) {
  const lib = (HOST.store && HOST.store.S && HOST.store.S.library) || [];
  const normSrc = (u) => String(u || '').trim().replace(/\/+$/, '');
  if (item.source === 'gutenberg') {
    const gid = String(item.gid ?? item.id ?? '').trim();
    if (!gid) return undefined;
    const want = `https://www.gutenberg.org/ebooks/${gid}`;
    return lib.find((d) => normSrc(d.source) === want
      || (d.extra && d.extra.explore_source === 'gutenberg' && String(d.extra.gid) === gid));
  }
  if (item.source === 'standard') {
    const raw = String(item.id || '').trim().replace(/\/+$/, '');
    if (!raw) return undefined;
    const want = raw.startsWith('http') ? raw : `https://standardebooks.org${raw.startsWith('/') ? raw : `/${raw}`}`;
    return lib.find((d) => normSrc(d.source) === want
      || (d.extra && d.extra.standard_path && normSrc(d.extra.standard_path) === raw));
  }
  if (item.source === 'librivox') {
    const id = String(item.id || '').trim();
    if (!id) return undefined;
    const ia = `https://archive.org/details/${encodeURIComponent(id)}`;
    const lv = `https://librivox.org/${id}`;
    return lib.find((d) => {
      const s = normSrc(d.source);
      return s === ia || s === lv || (d.extra && String(d.extra.librivox_id || '') === id);
    });
  }
  const want = normSrc(item.source);
  return lib.find((d) => normSrc(d.source) === want);
}

function remember(doc) {
  const S = HOST.store && HOST.store.S;
  if (!S || !doc || !doc.id) return;
  if (!S.library.some((d) => d.id === doc.id)) S.library.unshift(doc);
}

function openDoc(doc) {
  if (!doc) return;
  location.hash = doc.kind === 'audiobook' ? `#/x/listen/${enc(doc.id)}` : `#/read/${enc(doc.id)}`;
}

async function addItem(item, btn) {
  const { toast } = HOST.ui;
  const before = btn ? btn.textContent : '';
  if (btn) { btn.disabled = true; btn.textContent = 'Adding'; }
  try {
    const r = await HOST.api.post(`${API}/add`, { source: item.source, id: item.id, epub: item.epub || '',
      subjects: item.subjects || [] });
    remember(r.doc);
    toast(`Added “${r.doc.title}”`, { action: r.doc.kind === 'audiobook' ? 'Listen' : 'Open', ms: 6000,
      onAction: () => openDoc(r.doc) });
    return r.doc;
  } catch (e) {
    toast(e.message);
    if (btn) { btn.disabled = false; btn.textContent = before || 'Add to library'; }
    return null;
  }
}

// ---------------------------------------------------------------- discover page

const D = { data: null, filter: 'all', at: 0 };

async function renderDiscover(box) {
  const { h, icon } = HOST.ui;
  if (D.data && Date.now() - D.at < 15 * 60 * 1000) { paintDiscover(box); return; }
  box.replaceChildren(h('div', { class: 'xp-wait small muted' }, h('span', { class: 'spin' }), 'Gathering free books'));
  try {
    D.data = await HOST.api.get(`${API}/home`);
    D.at = Date.now();
  } catch (e) {
    box.replaceChildren(h('p', { class: 'small import__err', text: e.message }));
    return;
  }
  paintDiscover(box);
}

function paintDiscover(box) {
  const { h, icon } = HOST.ui;
  const shelves = (D.data && D.data.shelves) || [];
  const chips = h('div', { class: 'xp-chips', role: 'group', 'aria-label': 'Shelves' });
  const chip = (id, label, first = false) => {
    const b = h('button', { class: `key chip xp-chip${first ? ' xp-chip--search' : ''}`, type: 'button',
      'aria-pressed': String(D.filter === id), dataset: { shelf: id } }, first ? icon('search') : null, h('span', { text: label }));
    b.addEventListener('click', () => {
      if (first) { openSearch(); return; }
      D.filter = id;
      paintDiscover(box);
      const target = box.querySelector('.xp-shelf');
      if (target) target.scrollIntoView({ block: 'nearest' });
    });
    return b;
  };
  chips.append(chip('search', 'Search every shelf', true));
  chips.append(chip('all', 'Everything', false));
  chips.append(h('span', { class: 'xp-chips__gap', 'aria-hidden': 'true' }));
  for (const g of (D.data && D.data.genres) || []) chips.append(chip(g.id, g.title));
  const extra = [['standard', 'Standard Ebooks'], ['audiobooks', 'Audiobooks']];
  for (const [id, label] of extra) chips.append(chip(id, label));

  const rails = h('div', { class: 'xp-rails' });
  const shown = shelves.filter((s) => D.filter === 'all' || s.id === D.filter);
  for (const shelf of shown) rails.append(rail(shelf));
  if (!shown.length) rails.append(h('p', { class: 'small muted', text: 'Nothing on this shelf yet.' }));

  box.replaceChildren(h('div', { class: 'xp' }, chips, rails));
}

function rail(shelf) {
  const { h } = HOST.ui;
  const list = h('ol', { class: 'xp-rail', 'aria-label': shelf.title });
  for (const item of shelf.items || []) list.append(bookTile(item));
  return h('section', { class: 'xp-shelf', dataset: { shelf: shelf.id } },
    h('div', { class: 'xp-shelf__head' },
      h('h2', { class: 'h3', text: shelf.title }),
      h('span', { class: 'small muted', text: `${(shelf.items || []).length} books` })),
    list);
}

function bookTile(item) {
  const { h } = HOST.ui;
  const have = inLibrary(item);
  const btn = h('button', { class: 'xp-book__btn', type: 'button',
    'aria-label': `${item.title}${item.author ? ` by ${item.author}` : ''}${have ? ', in library' : ''}` },
    coverImg(item), h('span', { class: 'xp-book__t', text: item.title || 'Untitled' }),
    h('span', { class: 'xp-book__a small muted', text: byline(item) }));
  btn.addEventListener('click', () => openBook(item, have));
  return h('li', { class: 'xp-book' }, btn);
}

// ---------------------------------------------------------------- book sheet

function openBook(item, have) {
  const { h, icon, makeSheet, openSheet, toast } = HOST.ui;
  const sheet = makeSheet('xpBook', item.title || 'Book');
  sheet.head.textContent = item.title || 'Book';
  const body = sheet.body;
  const doc = have || inLibrary(item);
  const act = h('button', { class: 'key key--ink key--wide', type: 'button' },
    icon(doc ? 'play' : 'plus'), h('span', { text: doc ? (doc.kind === 'audiobook' ? 'Listen' : 'Open') : 'Add to library' }));
  act.addEventListener('click', async () => {
    if (doc) { sheet.el.close(); openDoc(doc); return; }
    const made = await addItem(item, act);
    if (made) { sheet.el.close(); }
  });
  const facts = [item.author || 'Unknown author'];
  if (item.source === 'librivox') facts.push('Read by volunteers');
  if (item.source === 'standard') facts.push('Standard Ebooks edition');
  if (item.downloads) facts.push(`${Number(item.downloads).toLocaleString()} downloads`);
  body.replaceChildren(
    h('div', { class: 'xp-book-sheet' }, coverImg(item, 'xp-cover xp-cover--big'),
      h('div', { class: 'xp-book-sheet__meta' }, h('p', { class: 'small muted', text: facts.join(' · ') }),
        item.note ? h('p', { class: 'xp-book-sheet__note', text: item.note }) : null,
        (item.subjects || []).length ? h('p', { class: 'small muted', text: (item.subjects || []).slice(0, 3).join(' · ') }) : null)),
    act);
  openSheet(sheet.el);
}

// ---------------------------------------------------------------- search sheet

function openSearch(initial = '') {
  const { h, icon, makeSheet, openSheet, toast } = HOST.ui;
  const sheet = makeSheet('xpSearch', 'Search free books');
  const input = h('input', { class: 'well', type: 'search', placeholder: 'Title or author', 'aria-label': 'Search free books', value: initial });
  const src = { value: 'gutenberg' };
  const chips = h('div', { class: 'xp-chips', role: 'group', 'aria-label': 'Where to search' });
  for (const [id, label] of [['gutenberg', 'Gutenberg'], ['standard', 'Standard Ebooks'], ['librivox', 'Audiobooks']]) {
    const b = h('button', { class: `key chip${id === src.value ? ' is-on' : ''}`, type: 'button', 'aria-pressed': String(id === src.value), dataset: { src: id } }, h('span', { text: label }));
    b.addEventListener('click', () => {
      src.value = id;
      for (const other of chips.querySelectorAll('[data-src]')) other.setAttribute('aria-pressed', String(other === b));
      if (input.value.trim()) go();
    });
    chips.append(b);
  }
  const list = h('ol', { class: 'xp-results' });
  const form = h('form', { class: 'xp-search__form' }, input,
    h('button', { class: 'key key--ink', type: 'submit' }, icon('search'), h('span', { text: 'Search' })));
  let seq = 0;
  async function go() {
    const q = input.value.trim();
    if (!q) return;
    const my = ++seq;
    list.replaceChildren(h('li', { class: 'xp-wait small muted' }, h('span', { class: 'spin' }), 'Looking'));
    try {
      const d = await HOST.api.get(`${API}/search?q=${enc(q)}&source=${enc(src.value)}`);
      if (my !== seq) return;
      list.replaceChildren();
      for (const item of d.items || []) list.append(resultRow(item));
      if (!list.children.length) list.append(h('li', { class: 'xp-wait small muted', text: `Nothing found for “${q}”.` }));
    } catch (e) {
      if (my !== seq) return;
      list.replaceChildren(h('li', { class: 'xp-wait small import__err', text: e.message }));
    }
  }
  form.addEventListener('submit', (e) => { e.preventDefault(); go(); });
  input.addEventListener('input', () => { if (input.value.trim().length > 2) { clearTimeout(input._t); input._t = setTimeout(go, 450); } });
  sheet.body.replaceChildren(form, chips, list);
  openSheet(sheet.el);
  input.focus();
  if (initial) go();
  return sheet;
}

function resultRow(item) {
  const { h } = HOST.ui;
  let doc = inLibrary(item) || null;
  const btn = h('button', { class: 'key chip', type: 'button' }, h('span', { text: doc ? 'Open' : 'Add' }));
  btn.addEventListener('click', async () => {
    if (doc) { openDoc(doc); return; }
    const made = await addItem(item, btn);
    if (made) { doc = made; btn.replaceChildren(h('span', { text: 'Open' })); btn.disabled = false; }
  });
  return h('li', { class: 'xp-row' }, coverImg(item, 'xp-cover xp-cover--row'),
    h('div', { class: 'xp-row__text' }, h('p', { class: 'xp-row__t', text: item.title }),
      h('p', { class: 'small muted', text: byline(item) })), btn);
}

// ---------------------------------------------------------------- more like this

async function openSimilar(doc) {
  const { h, icon, makeSheet, openSheet } = HOST.ui;
  const sheet = makeSheet('xpSimilar', 'More like this');
  sheet.body.replaceChildren(h('p', { class: 'xp-wait small muted' }, h('span', { class: 'spin' }), 'Finding neighbours'));
  const d = await HOST.api.get(`${API}/similar/${enc(doc.id)}`);
  const body = h('div', { class: 'xp-similar' });
  if (!(d.items || []).length) body.append(h('p', { class: 'small muted', text: 'No neighbours found for this one.' }));
  for (const item of d.items || []) body.append(resultRow(item));
  const why = [d.by && d.by.author, ...((d.by && d.by.subjects) || [])].filter(Boolean).slice(0, 2).join(' · ');
  sheet.body.replaceChildren(h('p', { class: 'small muted', text: why ? `Near ${why}` : 'Free books near this one' }), body);
  openSheet(sheet.el);
  return sheet;
}

// ---------------------------------------------------------------- audiobook player

function fmtTime(sec) {
  const s = Math.max(0, Math.round(sec || 0));
  const hh = Math.floor(s / 3600), mm = Math.floor((s % 3600) / 60), ss = s % 60;
  return hh ? `${hh}:${String(mm).padStart(2, '0')}:${String(ss).padStart(2, '0')}` : `${mm}:${String(ss).padStart(2, '0')}`;
}

async function renderListen(box, params) {
  const { h, icon, toast } = HOST.ui;
  if (LIVE) LIVE.stop();
  const id = String(params || '').trim();
  if (!id) { box.replaceChildren(h('p', { class: 'muted', text: 'Pick an audiobook from the library.' })); return; }
  box.replaceChildren(h('p', { class: 'xp-wait small muted' }, h('span', { class: 'spin' }), 'Opening the recording'));
  let d;
  try { d = await HOST.api.get(`${API}/audiobook/${enc(id)}`); }
  catch (e) { box.replaceChildren(h('p', { class: 'import__err', text: e.message })); return; }

  const total = d.total || d.sections.reduce((n, s) => n + (s.duration || 0), 0);
  const start = d.position || { section: 0, seconds: 0 };
  const doc = d.doc;
  const audio = new Audio();
  audio.preload = 'metadata';
  audio.className = 'xp-audio';
  audio.hidden = true;

  const initSpeed = readSpeed();
  const playBtn = h('button', { class: 'key key--round xp-play', type: 'button', 'aria-label': 'Play' }, icon('play', 'ico ico--fill'));
  const back = h('button', { class: 'key key--round key--sm xp-skip', type: 'button', 'aria-label': 'Back 15 seconds' }, icon('back'));
  const fwd = h('button', { class: 'key key--round key--sm xp-skip', type: 'button', 'aria-label': 'Forward 15 seconds' }, icon('next'));
  const speed = h('button', { class: 'key chip', type: 'button', 'aria-label': 'Playback speed' }, h('span', { text: `${initSpeed}×` }));
  const sleep = h('button', { class: 'key chip xp-sleep', type: 'button', 'aria-label': 'Sleep timer', 'aria-pressed': 'false' }, icon('moon'), h('span', { text: 'Sleep' }));
  const now = h('p', { class: 'xp-player__now', text: d.sections[start.section] ? d.sections[start.section].title : '' });
  const clock = h('span', { class: 'small muted', text: '0:00 / 0:00' });
  const seek = h('input', { class: 'xp-seek', type: 'range', min: '0', max: '1000', value: '0', 'aria-label': 'Chapter position' });
  const chapters = h('ol', { class: 'xp-chapters', 'aria-label': 'Chapters' });
  const rows = [];

  const state = { idx: Math.max(0, Math.min(d.sections.length - 1, start.section | 0)), speed: initSpeed, timer: 0, endAt: 0,
    saved: 0, playing: false };

  function chapterRow(sec, i) {
    const row = h('button', { class: 'xp-chapter', type: 'button', 'aria-current': String(i === state.idx) },
      h('span', { class: 'xp-chapter__n', text: String(i + 1).padStart(2, '0') }),
      h('span', { class: 'xp-chapter__t', text: sec.title }),
      h('span', { class: 'xp-chapter__d small muted', text: fmtTime(sec.duration) }));
    row.addEventListener('click', () => { load(i, 0, true, true); });
    return row;
  }

  function paintRows() {
    rows.forEach((r, i) => r.setAttribute('aria-current', String(i === state.idx)));
  }

  function load(i, seconds = 0, autoplay = false, record = false) {
    state.idx = Math.max(0, Math.min(d.sections.length - 1, i));
    const sec = d.sections[state.idx];
    // The app's web view plays remote https audio; CSP media-src allows archive.org.
    audio.src = sec.url;
    now.textContent = sec.title;
    paintRows();
    mediaSession();
    const set = () => { try { audio.currentTime = Math.max(0, seconds || 0); } catch { /* not ready yet */ } };
    if (audio.readyState >= 1) set(); else audio.addEventListener('loadedmetadata', set, { once: true });
    paintClock();
    if (autoplay) play();
    if (record) save(true);
  }

  function paintClock() {
    const dur = Number.isFinite(audio.duration) && audio.duration > 0 ? audio.duration : (d.sections[state.idx] || {}).duration || 0;
    const at = audio.currentTime || 0;
    clock.textContent = `${fmtTime(at)} / ${fmtTime(dur)}`;
    seek.value = String(dur ? Math.round((at / dur) * 1000) : 0);
    seek.style.setProperty('--at', `${dur ? (at / dur) * 100 : 0}%`);
  }

  function play() {
    if (HOST.player && HOST.player.playing) HOST.player.pause();
    audio.play().then(() => { state.playing = true; setIcon(playBtn, 'pause'); playBtn.setAttribute('aria-label', 'Pause'); })
      .catch(() => { state.playing = false; toast('Tap play to start the recording.'); });
  }
  function pause() {
    audio.pause();
    state.playing = false;
    setIcon(playBtn, 'play');
    playBtn.setAttribute('aria-label', 'Play');
    save();
  }

  function save(force = false) {
    const at = audio.currentTime || 0;
    if (!force && Math.abs(at - state.saved) < 4) return;
    state.saved = at;
    HOST.api.post(`${API}/audiobook/${enc(id)}/position`, { section: state.idx, seconds: at }).catch(() => {});
  }

  function mediaSession() {
    if (!('mediaSession' in navigator)) return;
    const sec = d.sections[state.idx] || {};
    navigator.mediaSession.metadata = new MediaMetadata({
      title: sec.title || doc.title, artist: doc.author || 'LibriVox', album: doc.title,
      artwork: doc.cover ? [{ src: doc.cover, sizes: '512x512', type: 'image/jpeg' }] : [],
    });
    navigator.mediaSession.setActionHandler('play', play);
    navigator.mediaSession.setActionHandler('pause', pause);
    navigator.mediaSession.setActionHandler('seekbackward', () => skip(-15));
    navigator.mediaSession.setActionHandler('seekforward', () => skip(15));
    navigator.mediaSession.setActionHandler('previoustrack', () => load(state.idx - 1, 0, state.playing));
    navigator.mediaSession.setActionHandler('nexttrack', () => load(state.idx + 1, 0, state.playing));
  }

  function skip(by) {
    const dur = Number.isFinite(audio.duration) ? audio.duration : 0;
    const at = Math.max(0, Math.min(dur || 1e9, (audio.currentTime || 0) + by));
    audio.currentTime = at;
    paintClock();
    if (by < 0 && at <= 0.2 && state.idx > 0) load(state.idx - 1, 0, state.playing);
  }

  function cycleSpeed() {
    const i = SPEEDS.indexOf(state.speed);
    state.speed = SPEEDS[(i + 1) % SPEEDS.length];
    audio.playbackRate = state.speed;
    const sp = speed.querySelector('span');
    if (sp) sp.textContent = `${state.speed}×`;
    else speed.textContent = `${state.speed}×`;
    try { localStorage.setItem('lorelei-explore-speed', String(state.speed)); } catch { /* private mode */ }
  }

  function setSleep(minutes) {
    clearTimeout(state.timer);
    state.endAt = 0;
    const label = sleep.querySelector('span');
    if (!minutes) {
      if (label) label.textContent = 'Sleep';
      sleep.setAttribute('aria-pressed', 'false');
      return;
    }
    state.endAt = Date.now() + minutes * 60000;
    if (label) label.textContent = `${minutes} min`;
    sleep.setAttribute('aria-pressed', 'true');
    state.timer = setTimeout(() => {
      pause();
      toast('Sleep timer stopped the recording.');
      state.endAt = 0;
      if (label) label.textContent = 'Sleep';
      sleep.setAttribute('aria-pressed', 'false');
    }, minutes * 60000);
    toast(`Sleeping in ${minutes} minutes.`);
  }

  audio.addEventListener('timeupdate', () => { paintClock(); save(); });
  audio.addEventListener('pause', () => { state.playing = false; setIcon(playBtn, 'play'); playBtn.setAttribute('aria-label', 'Play'); save(); });
  audio.addEventListener('play', () => { state.playing = true; setIcon(playBtn, 'pause'); playBtn.setAttribute('aria-label', 'Pause'); });
  audio.addEventListener('ended', () => { if (state.idx < d.sections.length - 1) load(state.idx + 1, 0, true, true); else { pause(); save(true); } });
  audio.addEventListener('error', () => { if (!state.stopped && audio.getAttribute('src')) toast('That chapter did not load. Try again in a moment.'); });
  audio.playbackRate = state.speed;

  playBtn.addEventListener('click', () => (state.playing ? pause() : play()));
  back.addEventListener('click', () => skip(-15));
  fwd.addEventListener('click', () => skip(15));
  speed.addEventListener('click', cycleSpeed);
  sleep.addEventListener('click', (e) => {
    HOST.ui.popover(e.currentTarget, SLEEPS.map((m) => ({ label: m ? `${m} minutes` : 'Off', icon: m ? 'timer' : 'x', run: () => setSleep(m) })), { label: 'Sleep timer' });
  });
  seek.addEventListener('input', () => {
    const dur = Number.isFinite(audio.duration) && audio.duration > 0 ? audio.duration : (d.sections[state.idx] || {}).duration || 0;
    audio.currentTime = (Number(seek.value) / 1000) * dur;
    paintClock();
  });

  for (const [i, sec] of d.sections.entries()) { const r = chapterRow(sec, i); rows.push(r); chapters.append(h('li', {}, r)); }
  paintRows();

  const narrators = (d.narrators || []).filter(Boolean);
  box.replaceChildren(h('article', { class: 'xp-listen' },
    h('header', { class: 'xp-listen__head' },
      coverImg({ ...doc, cover: doc.cover ? doc.cover : '' }, 'xp-cover xp-cover--big'),
      h('div', { class: 'xp-listen__meta' },
        h('p', { class: 'small muted', text: 'Audiobook · LibriVox' }),
        h('h1', { class: 'xp-listen__title', text: doc.title }),
        h('p', { class: 'xp-listen__by', text: doc.author || 'Unknown author' }),
        h('p', { class: 'small muted', text: `${d.sections.length} chapters · ${fmtTime(total)}${narrators.length ? ` · read by ${narrators.slice(0, 3).join(', ')}` : ''}` }))),
    h('section', { class: 'xp-player', 'aria-label': 'Player' },
      audio,
      now,
      seek,
      h('div', { class: 'xp-player__row' }, clock,
        h('div', { class: 'xp-player__transport' }, back, playBtn, fwd),
        h('div', { class: 'xp-player__side' }, h('div', { class: 'xp-player__keys' }, speed, sleep)))),
    chapters));

  LIVE = {
    stop() {
      state.stopped = true;
      removeEventListener('keydown', listenKeys);
      try { audio.pause(); } catch { /* already gone */ }
      save(true);
      clearTimeout(state.timer);
      audio.removeAttribute('src');
      audio.load();
      LIVE = null;
    },
    save: () => save(true),
  };

  load(state.idx, start.seconds || 0, false);
  state.saved = start.seconds || 0;
  mediaSession();
  if ('mediaSession' in navigator) navigator.mediaSession.playbackState = 'paused';
  addEventListener('keydown', listenKeys);
}

function listenKeys(e) {
  if (!LIVE) return;
  const tag = (e.target && e.target.tagName) || '';
  if (/INPUT|TEXTAREA|SELECT/.test(tag)) return;
  if (e.key === ' ') { e.preventDefault(); const b = document.querySelector('.xp-play'); if (b) b.click(); }
  if (e.key === 'ArrowLeft') { e.preventDefault(); const b = document.querySelector('[aria-label="Back 15 seconds"]'); if (b) b.click(); }
  if (e.key === 'ArrowRight') { e.preventDefault(); const b = document.querySelector('[aria-label="Forward 15 seconds"]'); if (b) b.click(); }
}
function setIcon(btn, name) {
  const use = btn.querySelector('use');
  if (use) use.setAttribute('href', `#i-${name}`);
}
function readSpeed() {
  try { const v = Number(localStorage.getItem('lorelei-explore-speed')); return SPEEDS.includes(v) ? v : 1; } catch { return 1; }
}
