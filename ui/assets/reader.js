// Reader: renders a chapter from the API, follows the voice word by word, tap to seek.
import { $, h, icon, api, enc, reducedMotion, getVoice, fillFace } from './util.js';
import { S, getDoc } from './store.js';
import { makePlayer, playerKind } from './playback.js';

// Desktop and the browser use the web Player (an <audio> element); Android uses the
// native queue player so a book keeps reading with the screen off.
export const player = makePlayer();
export { playerKind };
export const bus = new EventTarget();
const emit = (t, d = {}) => bus.dispatchEvent(new CustomEvent(t, { detail: d }));
export const R = { id: null, doc: null, paras: [], segs: [], chapters: [], marks: [], chap: -1, paraSegs: new Map(), cum: [0],
  els: new Map(), words: new Map(), curPara: -1, curWord: null, lineTop: null, follow: true, hosts: [], segSt: new Map(),
  loadSeq: 0, tapSeq: 0, active: false, saved: '' };

const norm = (s) => String(s || '').toLowerCase().replace(/[^a-z0-9]+/g, ' ').trim();
function lastLE(arr, x, key = (v) => v) { let lo = 0, hi = arr.length - 1, k = -1; while (lo <= hi) { const m = (lo + hi) >> 1; if (key(arr[m]) <= x) { k = m; lo = m + 1; } else hi = m - 1; } return k; }
export const chapterOfSeg = (i) => Math.max(0, lastLE(R.chapters, i, (c) => c.seg));
export const chapterOfPara = (p) => Math.max(0, lastLE(R.chapters, p, (c) => c.para));
export function chapRange(c) {
  const ch = R.chapters[c], nx = R.chapters[c + 1];
  return { p0: ch.para, p1: nx ? nx.para : R.paras.length, s0: ch.seg, s1: nx ? nx.seg : R.segs.length };
}
export function firstSegAfterPara(p) { const k = lastLE(R.segs, p, (s) => s.para) + 1; return k < R.segs.length ? k : null; }

function index() {
  R.paraSegs = new Map(); R.cum = [0];
  R.segs.forEach((s, i) => {
    if (!R.paraSegs.has(s.para)) R.paraSegs.set(s.para, []);
    R.paraSegs.get(s.para).push(i);
    R.cum.push(R.cum[i] + (s.n || 0));
  });
}

export async function openReader(id) {
  R.active = true;
  if (R.id === id && R.doc) {
    emit('opened');
    refreshStates();
    requestAnimationFrame(() => followEl(R.curWord || R.els.get(R.curPara), true, true));
    return;
  }
  const seq = ++R.loadSeq;
  saveProgress(); player.stop();
  R.id = id; R.doc = null; R.chap = -1; R.segSt.clear();
  $('#rBook').textContent = ''; $('#rChap').textContent = ''; $('#chapterTitle').textContent = ''; $('#endslip').hidden = true;
  $('#text').replaceChildren(h('div', { class: 'loading-page' }, h('span', { class: 'spin' }), 'Opening'));
  let d;
  try { d = await getDoc(id, { fresh: true }); }
  catch (e) {
    if (seq !== R.loadSeq) return;
    R.id = null;
    $('#text').replaceChildren(h('div', { class: 'slipstate slipstate--err' }, h('span', { text: e.message }), h('a', { class: 'key', href: '#/library' }, 'Back to library')));
    return;
  }
  if (seq !== R.loadSeq) return;
  R.doc = d.doc; R.paras = d.paras || []; R.segs = d.segments || []; R.marks = d.bookmarks || [];
  R.chapters = d.chapters && d.chapters.length ? d.chapters : [{ title: R.doc.title, para: 0, seg: 0 }];
  index();
  document.title = `${R.doc.title} · Lorelei`;
  $('#rBook').textContent = R.doc.title;
  R.hosts = [];
  if (R.doc.kind === 'podcast') R.hosts = await Promise.all(((R.doc.extra && R.doc.extra.hosts) || []).map(getVoice));
  if (seq !== R.loadSeq) return;
  player.load(id, R.segs.length, R.doc.kind === 'podcast' ? null : (R.doc.voice || d.voice_default || S.settings.voice));
  player.setSpeed(S.settings.speed || 1);
  R.follow = true; R.saved = '';
  let pos = R.doc.position || { seg: 0, t: 0 };
  // A copy saved while offline may be newer than the position the server knows about.
  try {
    const local = JSON.parse(localStorage.getItem(`lorelei:pos:${id}`) || 'null');
    if (local && Number.isFinite(Number(local.seg)) && (!pos.updated || Number(local.at) >= Number(pos.updated))) pos = local;
  } catch { /* no local position */ }
  const seg = Math.min(Math.max(0, pos.seg || 0), Math.max(0, R.segs.length - 1));
  renderChapter(R.segs.length ? chapterOfSeg(seg) : 0);
  emit('opened');
  if (R.segs.length) { player.cue(seg, pos.t || 0); requestAnimationFrame(() => followEl(R.els.get(R.segs[seg].para), true, true)); }
}

export function renderChapter(c) {
  R.chap = c;
  const { p0, p1 } = chapRange(c), ch = R.chapters[c];
  R.els.clear(); R.words.clear(); R.curPara = -1; R.curWord = null; R.lineTop = null;
  const first = R.paras[p0];
  const t = $('#chapterTitle');
  t.textContent = ch.title || '';
  t.hidden = !ch.title || (first && first.kind === 'h' && norm(first.text) === norm(ch.title))
    || (R.chapters.length === 1 && norm(ch.title) === norm(R.doc.title));
  const frag = document.createDocumentFragment();
  for (let p = p0; p < p1; p++) frag.append(paraEl(p));
  $('#text').replaceChildren(frag);
  const last = c >= R.chapters.length - 1, nx = R.chapters[c + 1];
  $('#endTitle').textContent = last ? 'The end' : `End of ${ch.title || 'this chapter'}`;
  $('#endNote').textContent = last ? 'You reached the end of this document.' : `Next: ${nx.title || 'the next chapter'}`;
  $('#endNext').textContent = last ? 'Back to library' : 'Continue to the next chapter';
  $('#endslip').hidden = false;
  paintMarks();
  refreshStates();
  emit('chapter', { c });
}

function paraEl(p) {
  const P = R.paras[p];
  const tag = P.kind === 'h' ? 'h3' : P.kind === 'q' ? 'blockquote' : 'p';
  const el = h(tag, { class: `para para--${P.kind || 'p'}${P.skip ? ' is-skip' : ''}`, dataset: { p } });
  if (P.skip) el.append(h('span', { class: 'para__skip', text: 'Not read aloud' }));
  else el.append(h('span', { class: 'para__state', role: 'img', 'aria-label': 'Not voiced yet' }));
  if (R.doc.kind === 'podcast' && P.role != null) {
    const v = R.hosts[P.role];
    el.append(h('span', { class: 'para__who', dataset: { role: P.role } }, fillFace(h('span', { class: 'vc-face' }), v), (v && v.title) || `Host ${P.role + 1}`));
  }
  el.append(h('span', { class: 'para__mark', title: 'Bookmarked' }, icon('bookmark')));
  const txt = h('span', { class: 'para__text' });
  const text = P.text || '';
  if (P.skip) txt.textContent = text;
  else {
    const re = /\S+/g, starts = [], spans = [];
    let last = 0, m;
    while ((m = re.exec(text))) {
      if (m.index > last) txt.append(text.slice(last, m.index));
      const s = document.createElement('span');
      s.className = 'w'; s.textContent = m[0]; s.dataset.o = m.index;
      txt.append(s); starts.push(m.index); spans.push(s);
      last = m.index + m[0].length;
    }
    if (last < text.length) txt.append(text.slice(last));
    R.words.set(p, { starts, spans });
  }
  el.append(txt);
  R.els.set(p, el);
  return el;
}

// ---------- per-paragraph synthesis state ----------
const ST_LABEL = { ready: 'Voice ready', pending: 'Preparing voice', missing: 'Not voiced yet', error: 'Could not voice this' };
export function paintPara(p) {
  const el = R.els.get(p), list = R.paraSegs.get(p);
  if (!el || !list) return;
  const sts = list.map((i) => R.segSt.get(i) || 'missing');
  const st = sts.includes('error') ? 'error' : sts.every((s) => s === 'ready') ? 'ready' : sts.includes('pending') ? 'pending' : 'missing';
  el.dataset.st = st;
  const dot = el.querySelector('.para__state');
  if (dot) { dot.setAttribute('aria-label', ST_LABEL[st]); dot.title = ST_LABEL[st]; }
}
export async function refreshStates() {
  if (!R.doc || R.chap < 0 || !R.active || !navigator.onLine) return;
  const { s0, s1 } = chapRange(R.chap), n = Math.min(400, s1 - s0);
  if (n <= 0) return;
  const id = R.id, c = R.chap;
  try {
    const v = player.voice ? `&voice=${enc(player.voice)}` : '';
    const d = await api.get(`/api/docs/${enc(id)}/ready?start=${s0}&n=${n}${v}`);
    if (id !== R.id || c !== R.chap) return;
    (d.states || []).forEach((st, k) => { const i = (d.start ?? s0) + k; const cur = R.segSt.get(i); if (cur !== 'error' || st === 'ready') R.segSt.set(i, st); });
  } catch { /* the dots stay as they were */ }
  for (const p of R.els.keys()) paintPara(p);
}
player.addEventListener('segstate', (e) => {
  const { i, st } = e.detail;
  if (st === 'pending' && R.segSt.get(i) === 'ready') return;
  R.segSt.set(i, st);
  if (R.segs[i]) paintPara(R.segs[i].para);
});

// ---------- following the voice ----------
export function setCurrent(i, { instant = false } = {}) {
  const s = R.segs[i]; if (!s) return;
  const p = s.para;
  if (chapterOfPara(p) !== R.chap) { renderChapter(chapterOfPara(p)); if (R.active) window.scrollTo({ top: 0 }); }
  if (p !== R.curPara) {
    const prev = R.curPara;
    const old = R.els.get(prev); if (old) old.classList.remove('is-current');
    R.curPara = p;
    if (prev >= 0 && R.els.has(prev)) {
      const lo = Math.min(prev, p), hi = Math.max(prev, p);
      for (let q = lo; q <= hi; q++) {
        const qEl = R.els.get(q);
        if (qEl) qEl.classList.toggle('is-done', q < p);
      }
    } else {
      for (const [q, qEl] of R.els) qEl.classList.toggle('is-done', q < p);
    }
    const el = R.els.get(p);
    if (el) { el.classList.add('is-current'); followEl(el, false, instant); }
    if (R.curWord && (!el || !el.contains(R.curWord))) { R.curWord.classList.remove('is-now'); R.curWord = null; }
    R.lineTop = null;
  }
  emit('para', { p, i });
}
export function setWord(span) {
  if (span === R.curWord) return;
  if (R.curWord) R.curWord.classList.remove('is-now');
  span.classList.add('is-now'); R.curWord = span;
  const top = span.offsetTop;
  if (top !== R.lineTop) { R.lineTop = top; followEl(span); }
}
export function highlightAt(i, t) {
  if (!player.words) return;
  const k = player.wordAt(t); if (k < 0) return;
  const w = player.words[k], seg = R.segs[i];
  const W = seg && R.words.get(seg.para); if (!W) return;
  const j = lastLE(W.starts, seg.o + w.s);
  if (j >= 0) setWord(W.spans[j]);
}
export function followEl(el, force = false, instant = false) {
  if (!el || !R.active || (!R.follow && !force)) return;
  const r = el.getBoundingClientRect(), vh = innerHeight;
  const dock = $('#dock').getBoundingClientRect().height;
  const isWord = el.classList.contains('w');
  const target = Math.round(vh * 0.3);
  if (!force && r.top >= 76 && r.bottom <= vh - dock - 40 && (!isWord || r.top <= vh * 0.56)) return;
  R.progScroll = performance.now();
  window.scrollBy({ top: r.top - target, behavior: instant || reducedMotion() ? 'auto' : 'smooth' });
}
function manualScroll() {
  if (!R.active || !R.doc || !R.follow) return;
  R.follow = false; $('#toVoice').hidden = false;
}
addEventListener('wheel', manualScroll, { passive: true });
addEventListener('touchmove', manualScroll, { passive: true });
addEventListener('keydown', (e) => { if (['PageUp', 'PageDown', 'Home', 'End'].includes(e.key)) manualScroll(); });
export function backToVoice() {
  R.follow = true; $('#toVoice').hidden = true;
  followEl(R.curWord || R.els.get(R.curPara), true);
}

// ---------- tap to seek ----------
function caretOffset(e, el) {
  const txt = el.querySelector('.para__text'); if (!txt) return 0;
  let node = null, off = 0;
  if (document.caretPositionFromPoint) { const c = document.caretPositionFromPoint(e.clientX, e.clientY); if (c) { node = c.offsetNode; off = c.offset; } }
  else if (document.caretRangeFromPoint) { const c = document.caretRangeFromPoint(e.clientX, e.clientY); if (c) { node = c.startContainer; off = c.startOffset; } }
  if (!node || !txt.contains(node)) return 0;
  const rg = document.createRange(); rg.setStart(txt, 0); rg.setEnd(node, off);
  return rg.toString().length;
}
function timeForChar(words, segOff) {
  let t = 0;
  for (const w of words || []) { if (w.s == null) continue; if (w.s <= segOff) t = w.a; else break; }
  return t;
}
export async function seekChar(p, off, span) {
  const list = R.paraSegs.get(p); if (!list || !list.length) return;
  let i = list[0];
  for (const k of list) if (R.segs[k].o <= off) i = k;
  const seq = ++R.tapSeq;
  R.follow = true; $('#toVoice').hidden = true;
  if (i !== player.cur || !player.done.has(i)) player.cue(i, 0);
  if (span) setWord(span);
  let t = 0;
  try { const info = await player.fetchInfo(i); t = timeForChar(info.words, off - R.segs[i].o); }
  catch (e) { if (seq === R.tapSeq) player.fail(e); return; }
  if (seq !== R.tapSeq) return;
  player.play(i, t);
}
export function goSeg(i, { play } = {}) {
  if (i == null || i < 0 || i >= R.segs.length) return;
  R.follow = true; $('#toVoice').hidden = true;
  const doPlay = play ?? player.playing;
  if (doPlay) player.play(i, 0); else player.cue(i, 0);
}
export function nextPara() {
  if (player.cur < 0) return;
  goSeg(firstSegAfterPara(R.segs[player.cur].para));
}
export function prevPara() {
  const i = player.cur; if (i < 0) return;
  const first = R.paraSegs.get(R.segs[i].para)[0];
  if (i > first || player.time() > 2) return goSeg(first);
  goSeg(first > 0 ? R.paraSegs.get(R.segs[first - 1].para)[0] : 0);
}
$('#text').addEventListener('click', (e) => {
  const sel = getSelection();
  if (sel && !sel.isCollapsed && String(sel).trim()) return;
  const el = e.target.closest('.para'); if (!el || !R.doc) return;
  const p = +el.dataset.p;
  if (R.paras[p].skip) { const i = firstSegAfterPara(p); if (i != null) goSeg(i, { play: true }); return; }
  const w = e.target.closest('.w');
  seekChar(p, w ? +w.dataset.o : caretOffset(e, el), w);
});

// ---------- marks + progress ----------
export function paintMarks() {
  const set = new Set(R.marks.map((b) => b.para));
  for (const [p, el] of R.els) el.classList.toggle('is-marked', set.has(p));
  emit('marks');
}
export function saveProgress(keepalive = false) {
  if (!R.id || !R.doc || player.cur < 0) return;
  const body = { seg: player.cur, t: Math.round(player.time() * 100) / 100 };
  const key = `${R.id}:${body.seg}:${body.t}`;
  if (key === R.saved) return;
  R.saved = key;
  R.doc.position = { ...body, updated: Date.now() / 1000 };
  try { localStorage.setItem(`lorelei:pos:${R.id}`, JSON.stringify({ ...body, at: Date.now() / 1000 })); } catch { /* private mode */ }
  if (!navigator.onLine) return;   // the local position is the record until the connection returns
  api.put(`/api/docs/${enc(R.id)}/progress`, body, keepalive ? { keepalive: true } : undefined).catch(() => { R.saved = ''; });
}
export function leaveReader() {
  if (!R.active) return;
  R.active = false;
  saveProgress();
  // Playback keeps going: the mini dock follows the voice on the library, Discover and feature pages.
  $('#toVoice').hidden = true;
}
