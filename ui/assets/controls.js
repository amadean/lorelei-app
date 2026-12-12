// Player dock, margin notes, bookmarks, sleep, speed, voice, Media Session and keyboard.
import { $, $$, h, icon, api, enc, toast, openSheet, closeSheet, getVoice, fillFace, fmtMin, pct, pressable, kindLabel, byline, cover } from './util.js';
import { S, saveSettings } from './store.js';
import { player, bus, R, chapRange, chapterOfSeg, highlightAt, setCurrent, nextPara, prevPara, goSeg, seekChar, backToVoice,
  saveProgress, paintMarks, renderChapter, refreshStates } from './reader.js';
import { openVoicePicker, openSleep, openConvo, openExport, tocTab } from './sheets.js';
import { host, emit as hostEmit, renderRows, popover } from './host.js';
import * as offline from './offline.js';

const SPEEDS = [0.25, 0.5, 0.75, 1, 1.25, 1.5, 1.75, 2, 2.25, 2.5, 3, 3.5, 4];
const pressPlay = pressable($('#play'));
const STATE = { playing: 'Reading', loading: 'Preparing the voice', paused: 'Paused', error: 'Stopped' };
let lastUi = 0, lastMsg = '';

// ---------- progress + margin notes ----------
export function updateProgress() {
  const i = player.cur; if (!R.doc || i < 0 || R.chap < 0) return;
  const { s0, s1 } = chapRange(R.chap), seg = R.segs[i]; if (!seg) return;
  const d = (player.audio && isFinite(player.audio.duration) && player.audio.duration) || player.duration || 0;
  const frac = d ? Math.min(1, player.time() / d) : 0;
  const done = R.cum[i] + frac * (seg.n || 0), total = R.cum[R.segs.length] || 1, chTot = (R.cum[s1] - R.cum[s0]) || 1;
  const chP = Math.max(0, Math.min(1, (done - R.cum[s0]) / chTot)), bookP = done / total;
  const rate = R.doc.chars ? R.doc.minutes / R.doc.chars : 0, sp = player.speed;
  const chLeft = (R.cum[s1] - done) * rate / sp, bookLeft = (total - done) * rate / sp;
  $('#grooveFill').style.width = `${(chP * 100).toFixed(2)}%`;
  $('#groove').setAttribute('aria-valuenow', String(Math.floor(chP * 100)));
  $('#groove').setAttribute('aria-valuetext', `${pct(chP)} of this chapter`);
  $('#tNow').textContent = pct(chP);
  $('#tLeft').textContent = `${fmtMin(chLeft)} left`;
  const many = R.chapters.length > 1, ch = R.chapters[R.chap];
  $('#mChap').textContent = ch.title || R.doc.title;
  $('#mChapOf').textContent = many ? `Chapter ${R.chap + 1} of ${R.chapters.length}` : kindLabel(R.doc.kind);
  $('#mChapPct').textContent = pct(chP);
  $('#mChapLeft').textContent = `${fmtMin(chLeft)} left in this ${many ? 'chapter' : 'part'}`;
  $('#mBookPct').textContent = pct(bookP);
  $('#mBookLeft').textContent = `${fmtMin(bookLeft)} left in all${sp !== 1 ? ` at ${sp}×` : ''}`;
  const where = many ? `Chapter ${R.chap + 1} of ${R.chapters.length} · ${pct(bookP)} of the book` : `${pct(bookP)} listened`;
  $('#status').textContent = `${lastMsg || STATE[player.state] || ''} · ${where}`;
}

function slipState() {
  for (const x of $$('.slipstate')) x.remove();
  const el = R.els.get(R.curPara), st = player.state;
  $('#mState').replaceChildren();
  if (!el) return;
  if (st === 'loading') {
    el.append(h('div', { class: 'slipstate', role: 'status' }, h('span', { class: 'spin' }), 'Preparing the voice'));
    $('#mState').append(h('span', { class: 'spin' }), 'Preparing the voice');
  } else if (st === 'error') {
    el.append(h('div', { class: 'slipstate slipstate--err', role: 'alert' }, h('span', { text: lastMsg || 'This part could not be played.' }),
      h('button', { class: 'key', type: 'button', onclick: (e) => { e.stopPropagation(); lastMsg = ''; player.play(player.cur, player.t0); } }, icon('retry'), 'Retry')));
    $('#mState').textContent = 'Stopped. See the paragraph.';
  } else $('#mState').textContent = STATE[st] || '';
}

// ---------- bookmarks ----------
function curMarks() { return R.marks.filter((b) => b.para === R.curPara); }
function paintBookmarkBtn() {
  const on = curMarks().length > 0;
  for (const b of $$('.js-bookmark')) { b.setAttribute('aria-pressed', String(on)); b.setAttribute('aria-label', on ? 'Remove bookmark' : 'Bookmark this paragraph'); }
}
export async function toggleBookmark() {
  if (!R.doc || player.cur < 0) return;
  const mine = curMarks();
  try {
    if (mine.length) {
      let res = null;
      for (const b of mine) res = await api.del(`/api/docs/${enc(R.id)}/bookmarks/${enc(b.id)}`);
      R.marks = (res && res.bookmarks) || R.marks.filter((b) => !mine.includes(b));
      toast('Bookmark removed');
    } else {
      const text = R.paras[R.curPara].text.trim();
      const note = text.length > 90 ? `${text.slice(0, 88).trim()}…` : text;
      const res = await api.post(`/api/docs/${enc(R.id)}/bookmarks`, { seg: player.cur, note });
      R.marks = (res && res.bookmarks) || [...R.marks, { id: res.id, seg: player.cur, para: R.curPara, note }];
      toast('Bookmarked');
    }
  } catch (e) { toast(e.message); }
  paintMarks();
}
function markLabel(b) {
  const c = chapterOfSeg(b.seg), ch = R.chapters[c];
  return { t: b.note || (R.paras[b.para] && R.paras[b.para].text.slice(0, 80)) || 'Bookmark', q: R.chapters.length > 1 ? ch.title : '' };
}
function paintMarkLists() {
  const sorted = [...R.marks].sort((a, b) => a.seg - b.seg);
  $('#mMarksH').hidden = !sorted.length;
  $('#mMarks').replaceChildren(...sorted.map((b) => h('li', {}, h('button', { type: 'button', onclick: () => goSeg(b.seg) }, icon('bookmark'), h('span', { text: markLabel(b).t })))));
  $('#marksList').replaceChildren(...(sorted.length ? sorted.map((b) => {
    const l = markLabel(b);
    return h('li', { class: 'row-mark' },
      h('button', { type: 'button', onclick: () => { closeSheet($('#tocSheet')); goSeg(b.seg); } }, h('span', {}, h('span', { class: 't', text: l.t }), l.q ? h('span', { class: 'q', text: l.q }) : null)),
      h('button', { class: 'key x', type: 'button', 'aria-label': 'Remove bookmark', onclick: async () => {
        try { const r = await api.del(`/api/docs/${enc(R.id)}/bookmarks/${enc(b.id)}`); R.marks = (r && r.bookmarks) || R.marks.filter((x) => x.id !== b.id); paintMarks(); }
        catch (e) { toast(e.message); }
      } }, icon('x')));
  }) : [h('li', { class: 'sheet-msg', text: 'No bookmarks yet. Press B or the bookmark key while listening.' })]));
  const { s0, s1 } = R.chap >= 0 ? chapRange(R.chap) : { s0: 0, s1: 0 };
  $('#grooveTicks').replaceChildren(...sorted.filter((b) => b.seg >= s0 && b.seg < s1).map((b) => {
    const t = h('i'); t.style.left = `${((R.cum[b.seg] - R.cum[s0]) / ((R.cum[s1] - R.cum[s0]) || 1)) * 100}%`; return t;
  }));
  paintBookmarkBtn();
}
function openToc() {
  if (!R.doc) return;
  $('#tocList').replaceChildren(...R.chapters.map((ch, c) => {
    const { s0, s1 } = chapRange(c);
    const mins = R.doc.chars ? ((R.cum[s1] - R.cum[s0]) * R.doc.minutes) / R.doc.chars : 0;
    return h('li', {}, h('button', { type: 'button', 'aria-current': String(c === R.chap), onclick: () => { closeSheet($('#tocSheet')); goChapter(c); } },
      h('span', { class: 't', text: ch.title || `Part ${c + 1}` }), h('span', { class: 'small muted tnum', text: fmtMin(mins) })));
  }));
  // feature tabs (e.g. Characters, Notes) after the two built-in ones
  for (const b of $$('#tocTabs [data-feat]')) b.remove();
  for (const t of host.items('tocTabs', { doc: R.doc })) {
    const b = h('button', { class: 'seg__b', role: 'tab', type: 'button', 'aria-selected': 'false', dataset: { feat: t.id }, text: t.label });
    b.addEventListener('click', () => {
      tocTab(false); $('#tocList').hidden = true; $('#tabChap').setAttribute('aria-selected', 'false');
      for (const x of $$('#tocTabs [data-feat]')) x.setAttribute('aria-selected', String(x === b));
      const box = $('#tocFeat'); box.hidden = false; box.replaceChildren();
      try { const r = t.render(box, { doc: R.doc, reader: R }); if (r && r.catch) r.catch((e) => box.replaceChildren(h('p', { class: 'small import__err', text: e.message }))); }
      catch (e) { box.replaceChildren(h('p', { class: 'small import__err', text: e.message })); }
    });
    $('#tocTabs').append(b);
  }
  tocTab(false);
  openSheet($('#tocSheet'));
  const cur = $('#tocList [aria-current=true]'); if (cur) cur.scrollIntoView({ block: 'center' });
}

// ---------- word menu (right-click / long-press) and selection toolbar ----------
function wordCtx(span) {
  const el = span.closest('.para'); if (!el || !R.doc) return null;
  const p = +el.dataset.p;
  return { doc: R.doc, p, off: +span.dataset.o, word: span.textContent, text: R.paras[p].text, reader: R };
}
$('#text').addEventListener('contextmenu', (e) => {
  const span = e.target.closest('.w'); if (!span) return;
  const ctx = wordCtx(span); if (!ctx) return;
  const items = host.items('wordActions', ctx).map((it) => ({ label: typeof it.label === 'function' ? it.label(ctx) : it.label, icon: it.icon, run: () => it.run(ctx) }));
  if (!items.length) return;
  e.preventDefault();
  popover(null, items, { x: e.clientX, y: e.clientY, label: `Actions for ${ctx.word}` });
});
let pressT = 0;
$('#text').addEventListener('touchstart', (e) => {
  const span = e.target.closest('.w'); if (!span) return;
  clearTimeout(pressT);
  pressT = setTimeout(() => {
    const ctx = wordCtx(span); if (!ctx) return;
    const items = host.items('wordActions', ctx).map((it) => ({ label: typeof it.label === 'function' ? it.label(ctx) : it.label, icon: it.icon, run: () => it.run(ctx) }));
    if (items.length) popover(span, items, { label: `Actions for ${ctx.word}` });
  }, 520);
}, { passive: true });
for (const ev of ['touchend', 'touchmove', 'touchcancel']) $('#text').addEventListener(ev, () => clearTimeout(pressT), { passive: true });
let selT = 0;
document.addEventListener('selectionchange', () => {
  clearTimeout(selT); selT = setTimeout(selectionBar, 260);
});
function selectionBar() {
  const sel = getSelection();
  if (!sel || sel.isCollapsed || !R.doc || !sel.rangeCount) return;
  const range = sel.getRangeAt(0);
  const a = range.startContainer.parentElement && range.startContainer.parentElement.closest('.para');
  const b = range.endContainer.parentElement && range.endContainer.parentElement.closest('.para');
  if (!a || a !== b || !$('#text').contains(a)) return;
  const text = String(sel).trim(); if (!text) return;
  const p = +a.dataset.p, full = R.paras[p].text, start = Math.max(0, full.indexOf(text));
  const ctx = { doc: R.doc, p, start, end: start + text.length, text, reader: R };
  const items = host.items('selectionActions', ctx).map((it) => ({ label: it.label, icon: it.icon, run: () => it.run(ctx) }));
  if (!items.length) return;
  const r = range.getBoundingClientRect();
  popover(null, items, { x: r.left + r.width / 2 - 60, y: r.bottom + 4, label: 'Selection actions' });
}
// word events for features (e.g. live captions, analytics)
let lastWordSent = null;
function goChapter(c) {
  const { s0, s1 } = chapRange(c);
  if (s1 > s0) goSeg(s0); else { renderChapter(c); window.scrollTo({ top: 0 }); }
}

// ---------- voice ----------
async function paintVoice() {
  if (!R.doc) return;
  if (R.doc.kind === 'podcast') {
    const names = R.hosts.map((v) => (v && v.title) || 'Host');
    $('#voiceName').textContent = names.join(' and ') || 'Hosts';
    $('#mVoice').textContent = names.join(' and ') || 'Hosts';
    fillFace($('#mFace'), R.hosts[0]);
    return;
  }
  const v = await getVoice(player.voice);
  $('#voiceName').textContent = (v && v.title) || 'Voice';
  $('#mVoice').textContent = (v && v.title) || 'Voice';
  fillFace($('#mFace'), v);
}
function pickVoice() {
  if (!R.doc) return;
  if (R.doc.kind === 'podcast') { toast('A conversation keeps its two hosts.'); return; }
  const lang = (R.doc.extra && R.doc.extra.lang) || '';
  openVoicePicker({ title: 'Voice', note: `For “${R.doc.title}”. Other documents keep their own voice.`, current: player.voice, lang,
    delivery: deliveryOf(player.voice), onDelivery: setDelivery, onPick: async (v) => {
    try { await api.patch(`/api/docs/${enc(R.id)}`, { voice: v.id }); } catch (e) { toast(e.message); return; }
    R.doc.voice = v.id;
    changeVoice(v.id);
  } });
}

// ---------- delivery (per-voice Fish sampling) ----------
const DELIVERY = { subtle: { temperature: 0.5, top_p: 0.6 }, expressive: { temperature: 0.9, top_p: 0.95 } };
function deliveryOf(voice) {
  const p = voice && S.presets ? S.presets[voice] : null;
  if (!p) return 'balanced';
  const t = Number(p.temperature);
  if (t >= 0.85) return 'expressive';
  if (t <= 0.6) return 'subtle';
  return 'balanced';
}
function revoice() {
  const wasPlaying = player.playing, i = player.cur, span = R.curWord;
  player.clearCache(); R.segSt.clear(); refreshStates();
  if (wasPlaying && span) seekChar(R.curPara, +span.dataset.o, span);
  else if (wasPlaying) player.play(i, 0); else if (i >= 0) player.cue(i, 0);
}
async function setDelivery(name) {
  const voice = player.voice;
  if (!voice) return;
  const r = await api.put('/api/presets', { voice, preset: name === 'balanced' ? null : DELIVERY[name] });
  if (r && r.presets) S.presets = r.presets;
  revoice();
  toast(name === 'balanced' ? 'Delivery back to the voice default' : `Delivery set to ${name}`);
}
function changeVoice(id) {
  const wasPlaying = player.playing, i = player.cur, span = R.curWord;
  player.setVoice(id); R.segSt.clear(); paintVoice(); refreshStates();
  if (wasPlaying && span) seekChar(R.curPara, +span.dataset.o, span);
  else if (wasPlaying) player.play(i, 0); else if (i >= 0) player.cue(i, 0);
}
document.addEventListener('defaultvoice', () => { if (R.doc && !R.doc.voice && R.doc.kind !== 'podcast') changeVoice(S.settings.voice); });
document.addEventListener('docvoice', (e) => {
  const d = e && e.detail;
  if (d && R.doc && R.id === d.id && R.doc.kind !== 'podcast') { R.doc.voice = d.voice; changeVoice(d.voice); }
});

// ---------- speed ----------
let speedT = 0;
function setSpeed(r) {
  player.setSpeed(r);
  $('#speedVal').textContent = `${r}×`;
  $('.js-slower').disabled = r <= SPEEDS[0]; $('.js-faster').disabled = r >= SPEEDS[SPEEDS.length - 1];
  clearTimeout(speedT); speedT = setTimeout(() => saveSettings({ speed: r }), 600);
  updateProgress(); mediaPosition(true);
}
function stepSpeed(dir) {
  const k = SPEEDS.findIndex((s) => s >= player.speed - 0.001);
  setSpeed(SPEEDS[Math.max(0, Math.min(SPEEDS.length - 1, (k < 0 ? 1 : k) + dir))]);
}

// ---------- sleep ----------
const SL = { mode: 'off', until: 0, timer: 0 };
function paintSleep() {
  const on = SL.mode !== 'off';
  const b = $('.js-sleep'); b.setAttribute('aria-pressed', String(on));
  b.dataset.mode = typeof SL.mode === 'number' ? 'timed' : SL.mode;
  $('#sleepLabel').textContent = SL.mode === 'chapter' ? 'End of chapter' : on ? `${Math.max(1, Math.ceil((SL.until - Date.now()) / 60000))} min` : 'Sleep';
  b.setAttribute('aria-label', on ? `Sleep timer: ${$('#sleepLabel').textContent}` : 'Sleep timer');
}
function setSleep(v) {
  clearInterval(SL.timer); SL.mode = v;
  if (typeof v === 'number') {
    SL.until = Date.now() + v * 60000;
    SL.timer = setInterval(() => { if (Date.now() >= SL.until) { setSleep('off'); player.pause(); toast('Sleep timer stopped the reading'); } else paintSleep(); }, 10000);
  }
  paintSleep();
}
player.shouldContinue = (next, cur) => !(SL.mode === 'chapter' && chapterOfSeg(next) !== chapterOfSeg(cur));
player.addEventListener('stopped', () => { setSleep('off'); toast('Stopped at the end of the chapter'); });

// ---------- player events ----------
let saveT = 0;
player.addEventListener('seg', (e) => {
  setCurrent(e.detail.i, { instant: !!e.detail.cued });
  lastMsg = '';
  slipState(); paintBookmarkBtn(); updateProgress(); paintMini();
  if (!e.detail.cued) { clearTimeout(saveT); saveT = setTimeout(() => saveProgress(), 400); }
});
player.addEventListener('words', (e) => { if (!player.audio || player.audio.paused) highlightAt(player.cur, player.t0); updateProgress(); void e; });
player.addEventListener('tick', (e) => {
  highlightAt(e.detail.i, e.detail.t);
  if (R.curWord && R.curWord !== lastWordSent) {
    lastWordSent = R.curWord;
    hostEmit('word', { word: R.curWord.textContent, p: R.curPara, i: player.cur });
  }
  const now = performance.now();
  if (now - lastUi > 250) { lastUi = now; updateProgress(); miniProgress(); mediaPosition(); }
});
player.addEventListener('state', (e) => {
  const st = e.detail.state;
  if (st === 'error') lastMsg = e.detail.message || 'This part could not be played.';
  else if (st === 'paused' && e.detail.blocked) lastMsg = 'Press play to start';
  else lastMsg = '';
  const pb = $('#play');
  pb.dataset.state = st === 'error' ? 'paused' : st;
  pb.setAttribute('aria-label', st === 'playing' || (st === 'loading' && player.wantPlay) ? 'Pause' : 'Play');
  slipState(); updateProgress(); paintMini();
  if ('mediaSession' in navigator) navigator.mediaSession.playbackState = st === 'playing' ? 'playing' : 'paused';
  mediaPosition(true);
});
player.addEventListener('paused', () => saveProgress());
player.addEventListener('finished', () => { saveProgress(); toast('Finished'); });
setInterval(() => { if (R.doc && player.playing) saveProgress(); }, 5000);
setInterval(() => { if (R.active && player.playing) refreshStates(); }, 8000);
// rAF stops in a hidden tab; the lock screen still needs a fresh position while playing.
setInterval(() => { if (player.playing) mediaPosition(); }, 1000);

function chapLabel() {
  if (!R.doc) return '';
  if (R.chapters.length < 2) return byline(R.doc);
  const c = Math.max(0, R.chap), t = (R.chapters[c].title || '').trim();
  const same = t.toLowerCase() === String(R.doc.title || '').trim().toLowerCase();
  return !t || same ? `Chapter ${c + 1} of ${R.chapters.length}` : t;
}
bus.addEventListener('opened', () => {
  paintVoice(); setSpeed(player.speed); paintSleep(); mediaMeta(); paintMarkLists(); updateProgress(); paintMini(); paintOffline();
  $('#rChap').textContent = chapLabel();
});
bus.addEventListener('chapter', () => {
  $('#rChap').textContent = chapLabel();
  paintMarkLists(); mediaMeta(); paintMini();
});
bus.addEventListener('marks', paintMarkLists);

// ---------- Media Session ----------
function mediaMeta() {
  if (!R.doc) return;
  const artist = R.doc.author || kindLabel(R.doc.kind);
  const artworkUrl = R.doc.cover ? new URL(R.doc.cover, location.href).href : null;
  if (typeof player.setMeta === 'function') {
    player.setMeta({ title: R.doc.title, artist, artworkUrl });
  }
  if (!('mediaSession' in navigator)) return;
  const art = artworkUrl ? [{ src: artworkUrl, sizes: '600x900', type: 'image/jpeg' }]
    : [{ src: '/icons/icon-512.png', sizes: '512x512', type: 'image/png' }, { src: '/icons/icon-192.png', sizes: '192x192', type: 'image/png' }];
  try {
    navigator.mediaSession.metadata = new MediaMetadata({ title: R.doc.title, artist,
      album: R.chapters.length > 1 && R.chap >= 0 ? R.chapters[R.chap].title : 'Lorelei', artwork: art });
  } catch { /* unsupported */ }
  mediaPosition();
}
// The lock screen and the media keys show where the voice is inside this part.
let lastPos = 0;
function mediaPosition(force = false) {
  if (!('mediaSession' in navigator) || !navigator.mediaSession.setPositionState) return;
  const now = performance.now();
  if (!force && now - lastPos < 900) return;
  lastPos = now;
  const a = player.audio;
  const dur = (a && isFinite(a.duration) && a.duration) || player.duration || 0;
  if (!dur || dur < 0.1) return;
  try {
    navigator.mediaSession.setPositionState({ duration: dur, playbackRate: player.speed,
      position: Math.max(0, Math.min(player.time(), dur - 0.05)) });
  } catch { /* some browsers refuse while loading */ }
}
if ('mediaSession' in navigator) {
  const ms = navigator.mediaSession, set = (a, f) => { try { ms.setActionHandler(a, f); } catch { /* unsupported action */ } };
  set('play', () => player.resume());
  set('pause', () => player.pause());
  set('previoustrack', () => prevPara());
  set('nexttrack', () => nextPara());
  set('seekbackward', (d) => player.seekBy(-((d && d.seekOffset) || 10)));
  set('seekforward', (d) => player.seekBy((d && d.seekOffset) || 10));
  set('seekto', (d) => {
    const t = Number(d && d.seekTime) || 0;
    const a = player.audio;
    const dur = (a && isFinite(a.duration) && a.duration) || player.duration || 0;
    if (dur && t > dur + 0.1 && player.cur + 1 < player.nseg) { player.play(player.cur + 1, Math.max(0, t - dur)); return; }
    if (a) { try { a.currentTime = Math.max(0, Math.min(t, (dur || t + 1) - 0.05)); } catch { /* ignore */ } }
    player.t0 = t;
    mediaPosition(true);
  });
}

// ---------- dock wiring ----------
$('#play').addEventListener('click', () => { if (!R.doc) return; lastMsg = ''; player.toggle(); });
$('.js-prev').addEventListener('click', prevPara);
$('.js-next').addEventListener('click', nextPara);
$('.js-slower').addEventListener('click', () => stepSpeed(-1));
$('.js-faster').addEventListener('click', () => stepSpeed(1));
for (const b of $$('.js-bookmark')) b.addEventListener('click', toggleBookmark);
for (const b of $$('.js-toc')) b.addEventListener('click', openToc);
for (const b of $$('.js-voice')) b.addEventListener('click', pickVoice);
$('.js-sleep').addEventListener('click', () => openSleep(SL.mode, setSleep));
$('.js-more').addEventListener('click', () => { renderRows($('#featDocActions'), 'docActions', { doc: R.doc, reader: R }); openSheet($('#moreSheet')); });
$('#moreSheet .js-convo').addEventListener('click', () => { closeSheet($('#moreSheet')); if (R.doc) openConvo(R.doc); });
$('#moreSheet .js-export').addEventListener('click', () => {
  closeSheet($('#moreSheet'));
  if (R.doc) openExport(R.doc, R.chapters.length > 1 ? { index: R.chap, title: R.chapters[R.chap].title } : null);
});
$('#toVoice').addEventListener('click', backToVoice);
$('#endNext').addEventListener('click', () => {
  if (R.chap >= R.chapters.length - 1) { location.hash = '#/library'; return; }
  goChapter(R.chap + 1);
});

// groove: click or drag to move within the chapter
const groove = $('#groove');
function grooveSeek(x, playNow) {
  if (!R.doc || R.chap < 0) return;
  const r = groove.getBoundingClientRect(), f = Math.max(0, Math.min(0.999, (x - r.left) / r.width));
  const { s0, s1 } = chapRange(R.chap); if (s1 <= s0) return;
  const want = R.cum[s0] + f * (R.cum[s1] - R.cum[s0]);
  let i = s0; while (i + 1 < s1 && R.cum[i + 1] <= want) i++;
  if (playNow) goSeg(i); else if (i !== player.cur) { R.follow = true; setCurrent(i); }
  return i;
}
let dragging = false;
groove.addEventListener('pointerdown', (e) => { dragging = true; groove.setPointerCapture(e.pointerId); grooveSeek(e.clientX, false); });
groove.addEventListener('pointermove', (e) => { if (dragging) grooveSeek(e.clientX, false); });
groove.addEventListener('pointerup', (e) => { if (!dragging) return; dragging = false; grooveSeek(e.clientX, true); });
groove.addEventListener('keydown', (e) => {
  if (e.key === 'ArrowLeft' || e.key === 'ArrowRight') { e.preventDefault(); e.stopPropagation(); (e.key === 'ArrowLeft' ? prevPara : nextPara)(); }
});

// keep reading text clear of the floating player
new ResizeObserver(() => {
  const hgt = Math.ceil($('#dock').getBoundingClientRect().height);
  if (hgt) document.documentElement.style.setProperty('--dock-h', `${hgt}px`);
}).observe($('#dock'));

// ---------- mini dock ----------
// Playback continues after the reader closes; this compact dock follows the voice everywhere else.
const mini = $('#mini');
function miniChapter() {
  if (!R.doc) return '';
  if (R.chapters.length < 2) return byline(R.doc);
  const c = Math.max(0, Math.min(R.chap, R.chapters.length - 1));
  const t = ((R.chapters[c] && R.chapters[c].title) || '').trim();
  const same = t.toLowerCase() === String(R.doc.title || '').trim().toLowerCase();
  return !t || same ? `Chapter ${c + 1} of ${R.chapters.length}` : t;
}
function paintMini() {
  const loaded = !!(R.doc && R.segs.length && player.cur >= 0);
  const here = document.body.dataset.view === 'reader';
  mini.hidden = !loaded || here;
  document.body.classList.toggle('has-mini', !mini.hidden);
  if (mini.hidden) return;
  $('#miniTitle').textContent = R.doc.title || 'Untitled';
  $('#miniChap').textContent = miniChapter();
  const box = $('#miniCover');
  if (box.dataset.doc !== R.id) {
    box.dataset.doc = R.id;
    box.replaceChildren(cover(R.doc));
  }
  const st = player.state === 'error' ? 'paused' : player.state;
  mini.dataset.state = st;
  $('#miniPlay').setAttribute('aria-label', player.playing ? 'Pause' : 'Play');
  miniProgress();
}
function miniProgress() {
  const i = player.cur; if (!R.doc || i < 0 || !R.segs[i]) return;
  const d = (player.audio && isFinite(player.audio.duration) && player.audio.duration) || player.duration || 0;
  const frac = d ? Math.min(1, player.time() / d) : 0;
  const done = R.cum[i] + frac * (R.segs[i].n || 0), total = R.cum[R.segs.length] || 1;
  $('#miniFill').style.width = `${(Math.min(1, done / total) * 100).toFixed(2)}%`;
}
$('#miniOpen').addEventListener('click', () => { if (R.id) location.hash = `#/read/${enc(R.id)}`; });
$('#miniPlay').addEventListener('click', () => { if (!R.doc) return; lastMsg = ''; player.toggle(); });
host.bus.addEventListener('route', paintMini);

// ---------- offline copy ----------
function paintOffline() {
  const btn = $('#offlineBtn'); if (!btn) return;
  const id = R.id, on = !!(id && offline.has(id)), running = !!(id && offline.busy(id));
  btn.disabled = running;
  $('#offlineLabel').textContent = on ? 'Remove offline copy' : running ? 'Saving for offline' : 'Download for offline';
  const it = on ? offline.list()[id] : null;
  $('#offlineNote').textContent = it ? `${offline.fmtBytes(it.bytes)} on this device` : 'Listen without a connection';
}
async function toggleOffline() {
  if (!R.doc || !R.id || offline.busy(R.id)) return;
  if (offline.has(R.id)) {
    try { await offline.remove(R.id); toast('Offline copy removed'); }
    catch (e) { toast(e.message); }
    paintOffline();
    return;
  }
  const box = $('#offlineJob'), bar = $('#offlineBar'), note = $('#offlineDetail');
  box.hidden = false; bar.style.width = '0%'; note.textContent = 'Preparing';
  const paint = ({ phase, status, detail, progress, done, total }) => {
    if (phase === 'voice') {
      let p = Number(progress) || 0; if (p > 1) p /= 100;
      bar.style.width = `${Math.round((status === 'done' ? 1 : p) * 100)}%`;
      note.textContent = status === 'queued' ? 'Waiting to start' : `Voicing ${detail || 'the document'}`;
    } else {
      bar.style.width = `${total ? Math.round((done / total) * 100) : 0}%`;
      note.textContent = `Saving ${done} of ${total} parts`;
    }
  };
  try {
    const res = await offline.download(R.doc, { onProgress: paint });
    box.hidden = true;
    toast(`Saved for offline · ${offline.fmtBytes(res.bytes)}`);
  } catch (e) {
    note.textContent = e.message;
    toast(e.message);
  }
  paintOffline();
}
offline.bus.addEventListener('change', paintOffline);
$('#offlineBtn').addEventListener('click', toggleOffline);

// ---------- keyboard ----------
export function onReaderKey(e) {
  if (e.metaKey || e.ctrlKey || e.altKey) return false;
  const k = e.key;
  if (k === ' ' || e.code === 'Space') { e.preventDefault(); if (!e.repeat) { pressPlay(); player.toggle(); } return true; }
  if (k === 'ArrowLeft') { e.preventDefault(); prevPara(); return true; }
  if (k === 'ArrowRight') { e.preventDefault(); nextPara(); return true; }
  if (k === 'ArrowUp') { e.preventDefault(); stepSpeed(1); return true; }
  if (k === 'ArrowDown') { e.preventDefault(); stepSpeed(-1); return true; }
  if (k === 'b' || k === 'B') { e.preventDefault(); toggleBookmark(); return true; }
  return false;
}
