// Sheets: voice picker, sleep timer, settings, conversation and export jobs.
import { $, $$, h, icon, setIcon, api, enc, sleep, toast, openSheet, closeSheet, getVoice, rememberVoice, fillFace, fmtMin, langName } from './util.js';
import { S, saveSettings, go } from './store.js';
import { resolvedTheme, setTheme } from './theme.js';
import { renderBlocks } from './host.js';
import * as offline from './offline.js';

// ---------- voice picker ----------
const V = { q: '', mine: false, page: 1, total: 0, current: null, onPick: null, preview: new Audio(), btn: null, seq: 0,
  lang: '', langOn: false, delivery: 'balanced', onDelivery: null };
V.preview.preload = 'none';

function paintDelivery() {
  const box = $('#voiceDelivery');
  box.hidden = !V.current || !V.onDelivery;
  for (const b of $$('#deliverySeg .seg__b')) b.setAttribute('aria-checked', String(b.dataset.del === V.delivery));
}

export function openVoicePicker({ title = 'Voice', note = '', current, onPick, lang = '', delivery = 'balanced', onDelivery = null }) {
  V.current = current; V.onPick = onPick;
  V.delivery = delivery || 'balanced'; V.onDelivery = onDelivery;
  V.lang = String(lang || '').toLowerCase(); V.langOn = !!V.lang;
  $('#voiceH').textContent = title;
  $('#voiceFor').textContent = note; $('#voiceFor').hidden = !note;
  $('#voiceLangRow').hidden = !V.lang;
  if (V.lang) {
    $('#voiceLangTxt').textContent = V.langOn ? `In ${langName(V.lang)}` : 'All languages';
    $('#voiceLang').setAttribute('aria-pressed', String(V.langOn));
    $('#voiceLangHint').textContent = V.langOn ? 'Tap for every language' : `Tap to show ${langName(V.lang)} voices`;
  }
  paintDelivery();
  openSheet($('#voiceSheet'));
  loadVoices(1);
}
async function loadVoices(page) {
  const seq = ++V.seq, ul = $('#voices');
  V.page = page;
  if (page === 1) ul.replaceChildren(h('li', { class: 'sheet-msg' }, h('span', { class: 'spin' }), 'Loading voices'));
  $('#voiceMore').disabled = true;
  try {
    const lang = V.langOn ? `&lang=${enc(V.lang)}` : '';
    const d = await api.get(`/api/voices?q=${enc(V.q)}&mine=${V.mine}${lang}&page=${page}`);
    if (seq !== V.seq) return;
    if (page === 1) ul.replaceChildren();
    V.total = (d && d.total) || 0;
    const items = (d && d.items) || [];
    for (const v of items) { rememberVoice(v); ul.append(voiceRow(v)); }
    const shown = ul.querySelectorAll('.voice').length;
    $('#voiceMore').hidden = !items.length || shown >= V.total;
    $('#voiceTotal').textContent = V.total ? `${shown} of ${V.total}` : '';
    if (!shown) ul.append(h('li', { class: 'sheet-msg', text: V.mine ? 'You have no voices of your own yet.' : 'No voices match.' }));
  } catch (e) {
    if (seq !== V.seq) return;
    ul.replaceChildren(h('li', { class: 'sheet-msg' }, h('span', { text: e.message }), h('button', { class: 'key chip', type: 'button', onclick: () => loadVoices(page) }, 'Retry')));
  } finally { $('#voiceMore').disabled = false; }
}
function voiceRow(v) {
  const sel = v.id === V.current;
  const tags = [...(v.lang || []).map((l) => String(l).toUpperCase()), ...(v.tags || []).slice(0, 4)].join(', ');
  const pick = h('button', { class: 'voice__pick', type: 'button', 'aria-pressed': String(sel) },
    fillFace(h('span', { class: 'vc-face' }), v),
    h('span', { class: 'voice__txt' },
      h('span', { class: 'voice__name' }, h('span', { text: v.title || 'Untitled voice' }), sel ? icon('check') : null),
      h('span', { class: 'voice__tags', text: tags || (v.description || '').trim() })));
  pick.addEventListener('click', () => { stopPreview(); closeSheet($('#voiceSheet')); if (V.onPick) V.onPick(v); });
  const prev = h('button', { class: 'key key--icon voice__prev', type: 'button', 'aria-label': `Preview ${v.title || 'voice'}`, disabled: !v.sample }, icon('play', 'ico ico--fill'));
  prev.addEventListener('click', () => preview(v, prev));
  return h('li', { class: `voice${sel ? ' is-sel' : ''}` }, pick, prev);
}
function preview(v, btn) {
  if (V.btn === btn) { stopPreview(); return; }
  stopPreview();
  V.preview.src = v.sample;
  V.btn = btn; btn.classList.add('is-playing'); setIcon(btn, 'pause');
  V.preview.onended = stopPreview;
  V.preview.play().catch((e) => { if (e.name !== 'AbortError') toast(`Preview failed: ${e.message}`); stopPreview(); });
}
function stopPreview() {
  V.preview.pause();
  if (V.btn) { V.btn.classList.remove('is-playing'); setIcon(V.btn, 'play'); }
  V.btn = null;
}

// ---------- sleep ----------
export function openSleep(current, onPick) {
  const opts = [['off', 'Off'], [15, '15 minutes'], [30, '30 minutes'], [45, '45 minutes'], ['chapter', 'End of chapter']];
  $('#sleepOpts').replaceChildren(...opts.map(([v, label]) => {
    const on = String(v) === String(current);
    return h('button', { class: 'opt', type: 'button', role: 'menuitemradio', 'aria-checked': String(on), onclick: () => { closeSheet($('#sleepSheet')); onPick(v); } },
      icon(on ? 'check' : 'timer'), h('span', { text: label }));
  }));
  openSheet($('#sleepSheet'));
}

// ---------- settings ----------
function lexRow(word = '', say = '') {
  const li = h('li', {},
    h('input', { class: 'well', type: 'text', value: word, placeholder: 'Word', 'aria-label': 'Word', 'data-k': 'w' }),
    h('input', { class: 'well', type: 'text', value: say, placeholder: 'Say it as', 'aria-label': 'Say it as', 'data-k': 's' }),
    h('button', { class: 'key', type: 'button', 'aria-label': 'Remove word', onclick: () => li.remove() }, icon('x')));
  return li;
}
async function paintDefaultVoice() {
  const v = await getVoice(S.settings.voice);
  fillFace($('#setVoice .vc-face'), v);
  $('#setVoiceName').textContent = (v && v.title) || 'Choose';
}
function paintTheme() { for (const b of $$('#setTheme .seg__b')) b.setAttribute('aria-checked', String(b.dataset.v === (S.settings.theme || 'auto'))); }
export function openSettings() {
  paintDefaultVoice(); paintTheme();
  $('#setSkip').checked = !!S.settings.skip_refs;
  const words = Object.entries(S.lexicon || {});
  $('#lexList').replaceChildren(...(words.length ? words.map(([w, s]) => lexRow(w, s)) : [lexRow()]));
  offline.renderSettings($('#offlineList'));
  renderBlocks($('#featSettings'), 'settingsSections', {});
  openSheet($('#settingsSheet'));
}

// ---------- jobs ----------
const STEP = { queued: 'Waiting to start', writing: 'Writing the script', voicing: 'Recording the voices', done: 'Done', error: 'It did not work' };
async function pollJob(job, paint) {
  for (;;) {
    let j;
    try { j = await api.get(`/api/jobs/${enc(job)}`); } catch (e) { j = { status: 'error', detail: e.message }; }
    paint(j);
    if (j.status === 'done' || j.status === 'error') return j;
    await sleep(1500);
  }
}
function painter(bar, detail) {
  return (j) => {
    let p = Number(j.progress) || 0; if (p > 1) p /= 100;
    bar.style.width = `${Math.round((j.status === 'done' ? 1 : p) * 100)}%`;
    const step = STEP[j.status] || j.status;
    detail.textContent = j.detail && j.status !== 'done' ? `${step}. ${j.detail}` : step;
    detail.classList.toggle('import__err', j.status === 'error');
  };
}

// conversation
const C = { doc: null, hosts: [], job: null };
async function paintHosts() {
  for (const b of $$('#convoSheet .host')) {
    const v = await getVoice(C.hosts[+b.dataset.host]);
    fillFace(b.querySelector('.vc-face'), v);
    b.querySelector('.host__name').textContent = (v && v.title) || 'Choose';
  }
}
export function openConvo(doc) {
  if (C.doc !== doc.id || !C.job) {
    C.doc = doc.id;
    const pv = S.settings.podcast_voices || [];
    C.hosts = [pv[0] || S.settings.voice, pv[1] || pv[0] || S.settings.voice];
    $('#convoJob').hidden = true; $('#convoGo').disabled = false;
  }
  $('#convoH').textContent = 'Make a conversation';
  paintHosts();
  openSheet($('#convoSheet'));
}
async function startConvo() {
  const minutes = +$('#convoMin').value;
  $('#convoGo').disabled = true; $('#convoJob').hidden = false;
  const paint = painter($('#convoBar'), $('#convoDetail'));
  paint({ status: 'queued', progress: 0 });
  try {
    const { job } = await api.post(`/api/podcast/${enc(C.doc)}`, { minutes, hosts: C.hosts });
    C.job = job;
    const j = await pollJob(job, paint);
    C.job = null;
    if (j.status === 'done' && j.result) {
      closeSheet($('#convoSheet'));
      toast('Your conversation is ready');
      go(j.result);
    } else $('#convoGo').disabled = false;
  } catch (e) { C.job = null; paint({ status: 'error', detail: e.message }); $('#convoGo').disabled = false; }
}

// export
const X = { doc: null, chapter: null, job: null };
export function openExport(doc, chapter) {
  if (X.doc !== doc.id) { X.doc = doc.id; $('#exportJob').hidden = true; $('#exportLink').hidden = true; $('#exportGo').hidden = false; $('#exportGo').disabled = false; }
  X.chapter = chapter;
  $('#expDocNote').textContent = `About ${fmtMin(doc.minutes)} of audio`;
  $('#expChapNote').textContent = chapter ? chapter.title : '';
  openSheet($('#exportSheet'));
}
async function startExport() {
  const whole = $('#exportSheet input[name=exp]:checked').value === 'doc';
  $('#exportGo').disabled = true; $('#exportJob').hidden = false; $('#exportLink').hidden = true;
  const paint = painter($('#exportBar'), $('#exportDetail'));
  paint({ status: 'queued', progress: 0 });
  try {
    const { job } = await api.post(`/api/docs/${enc(X.doc)}/export`, whole || !X.chapter ? {} : { chapter: X.chapter.index });
    X.job = job;
    const j = await pollJob(job, paint);
    X.job = null;
    const res = j.result ? String(j.result) : '';
    if (j.status === 'done' && /^(?:\/|asset:|https?:\/\/asset\.localhost\/)/i.test(res)) {
      const a = $('#exportLink');
      a.href = res; a.setAttribute('download', decodeURIComponent(res).split(/[\\/]/).pop() || 'export.mp3');
      a.hidden = false; $('#exportGo').hidden = true;
      if (!$('#exportSheet').open) toast('Your MP3 is ready', { action: 'Save', onAction: () => a.click(), ms: 10000 });
    } else $('#exportGo').disabled = false;
  } catch (e) { X.job = null; paint({ status: 'error', detail: e.message }); $('#exportGo').disabled = false; }
}

export function wireSheetUI() {
  $('#voiceSheet').addEventListener('close', stopPreview);
  let t = 0;
  $('#voiceForm').addEventListener('submit', (e) => { e.preventDefault(); clearTimeout(t); V.q = $('#voiceQ').value.trim(); loadVoices(1); });
  $('#voiceQ').addEventListener('input', () => { clearTimeout(t); t = setTimeout(() => { V.q = $('#voiceQ').value.trim(); loadVoices(1); }, 350); });
  $('#voiceMine').addEventListener('change', (e) => { V.mine = e.target.checked; loadVoices(1); });
  $('#voiceLang').addEventListener('click', () => {
    if (!V.lang) return;
    V.langOn = !V.langOn;
    $('#voiceLangTxt').textContent = V.langOn ? `In ${langName(V.lang)}` : 'All languages';
    $('#voiceLang').setAttribute('aria-pressed', String(V.langOn));
    $('#voiceLangHint').textContent = V.langOn ? 'Tap for every language' : `Tap to show ${langName(V.lang)} voices`;
    loadVoices(1);
  });
  for (const b of $$('#deliverySeg .seg__b')) b.addEventListener('click', async () => {
    const was = V.delivery;
    V.delivery = b.dataset.del;
    paintDelivery();
    if (V.onDelivery) {
      try { await V.onDelivery(V.delivery); } catch (e) { V.delivery = was; paintDelivery(); toast(e.message); }
    }
  });
  $('#voiceMore').addEventListener('click', () => loadVoices(V.page + 1));
  $('#tabChap').addEventListener('click', () => tocTab(false));
  $('#tabMarks').addEventListener('click', () => tocTab(true));
  $('#setVoice').addEventListener('click', () => openVoicePicker({ title: 'Default voice', note: 'Used for documents without their own voice.', current: S.settings.voice,
    onPick: async (v) => { await saveSettings({ voice: v.id }); paintDefaultVoice(); document.dispatchEvent(new CustomEvent('defaultvoice')); } }));
  for (const b of $$('#setTheme .seg__b')) b.addEventListener('click', () => { setTheme(b.dataset.v); paintTheme(); });
  $('#setSkip').addEventListener('change', (e) => saveSettings({ skip_refs: e.target.checked }));
  $('#lexAdd').addEventListener('click', () => { const r = lexRow(); $('#lexList').append(r); r.querySelector('input').focus(); });
  $('#lexSave').addEventListener('click', async () => {
    const map = {};
    for (const li of $$('#lexList li')) {
      const w = li.querySelector('[data-k=w]').value.trim(), s = li.querySelector('[data-k=s]').value.trim();
      if (w && s) map[w] = s;
    }
    try { await api.put('/api/lexicon', map); S.lexicon = map; toast('Pronunciations saved'); }
    catch (e) { toast(`Not saved: ${e.message}`); }
  });
  $('#convoMin').addEventListener('input', (e) => { $('#convoMinOut').textContent = `${e.target.value} min`; });
  for (const b of $$('#convoSheet .host')) b.addEventListener('click', () => {
    const k = +b.dataset.host;
    openVoicePicker({ title: k ? 'Second host' : 'First host', current: C.hosts[k], onPick: (v) => { C.hosts[k] = v.id; paintHosts(); } });
  });
  $('#convoGo').addEventListener('click', startConvo);
  $('#exportGo').addEventListener('click', startExport);
  void resolvedTheme;
}
export function tocTab(marks) {
  $('#tabChap').setAttribute('aria-selected', String(!marks));
  $('#tabMarks').setAttribute('aria-selected', String(marks));
  $('#tocList').hidden = marks; $('#marksList').hidden = !marks;
  $('#tocFeat').hidden = true;
  for (const x of $$('#tocTabs [data-feat]')) x.setAttribute('aria-selected', 'false');
}
