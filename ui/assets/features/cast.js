// Character voices: the people who speak in a book, and the voice each one speaks in.
// The reader plays a quoted line in its character's voice because every quoted span is its
// own segment with a role; this file only shows the cast and lets the owner change it.
import { openVoicePicker } from '../sheets.js';

let H = null;
const S = { doc: null, view: null, sheet: null, busy: false, audio: null, btn: null };

const castOf = (doc) => (doc && doc.extra && doc.extra.cast) || null;
const enc = (s) => encodeURIComponent(s);
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

function stateOf(doc) {
  const c = castOf(doc);
  if (!c || !(c.characters || []).length) return 'Not set up';
  const n = c.characters.length;
  return c.enabled ? `On, ${n} ${n === 1 ? 'character' : 'characters'}` : 'Off';
}

function setIcon(btn, name) {
  const use = btn && btn.querySelector('use');
  if (use) use.setAttribute('href', `#i-${name}`);
}

export default function init(host) {
  H = host;
  host.add('docActions', {
    id: 'cast', label: 'Character voices', icon: 'users', order: 40,
    sub: ({ doc }) => stateOf(doc),
    when: ({ doc }) => !!doc && doc.kind !== 'podcast',
    run: ({ doc }) => openCast(doc),
  });
  host.add('tocTabs', {
    id: 'cast', label: 'Characters', order: 20,
    when: ({ doc }) => !!doc && doc.kind !== 'podcast' && !!castOf(doc),
    render: (box, { doc }) => paintTab(box, doc),
  });
  host.bus.addEventListener('route', stopPreview);
}

// ---------------------------------------------------------------- the sheet

function sheet() {
  if (!S.sheet) {
    S.sheet = H.ui.makeSheet('castSheet', 'Character voices');
    S.sheet.el.addEventListener('close', stopPreview);
  }
  return S.sheet;
}

function openCast(doc) {
  stopPreview();
  S.doc = doc;
  H.ui.openSheet(sheet().el);
  paint(doc);
}

async function paint(doc) {
  const { h, icon } = H.ui;
  const body = sheet().body;
  body.replaceChildren(h('p', { class: 'small muted' }, h('span', { class: 'spin' }), 'Reading the cast'));
  let view;
  try {
    view = await H.api.get(`/api/cast/${enc(doc.id)}`);
  } catch (e) {
    body.replaceChildren(h('p', { class: 'small import__err', text: e.message }));
    return;
  }
  if (S.doc && S.doc.id !== doc.id) return;
  S.view = view;
  const cast = view.cast || {};
  const chars = cast.characters || [];
  const total = (view.chapters && view.chapters.total) || 0;
  const done = (view.chapters && view.chapters.analyzed) || 0;

  const on = !!view.enabled;
  const switchRow = h('div', { class: 'seg seg--inline', role: 'group', 'aria-label': 'Character voices' },
    h('button', { class: 'seg__b', type: 'button', 'aria-checked': String(on), disabled: !chars.length,
      onclick: () => setEnabled(doc, true) }, 'On'),
    h('button', { class: 'seg__b', type: 'button', 'aria-checked': String(!on), disabled: !chars.length,
      onclick: () => setEnabled(doc, false) }, 'Off'));

  body.replaceChildren();

  if (!chars.length) {
    body.append(
      h('p', { class: 'small muted cast-note', text: 'Find who speaks in this book and give each of them a voice of their own. The narrator keeps reading everything outside the quotation marks.' }),
      h('button', { class: 'key key--ink key--wide', type: 'button', onclick: (e) => analyze(doc, 3, e.currentTarget) }, 'Find the characters'),
      h('p', { class: 'small muted', text: 'It reads the first three chapters. You can do more later.' }),
      progressBox());
    return;
  }

  const voices = await Promise.all(chars.map((c) => H.ui.getVoice(c.voice)));
  const lines = view.lines || chars.reduce((n, c) => n + (c.count || 0), 0);
  body.append(
    switchRow,
    h('p', { class: 'small muted cast-note',
      text: `${chars.length} ${chars.length === 1 ? 'character speaks' : 'characters speak'} ${lines} ${lines === 1 ? 'line' : 'lines'}, read from the first ${done} ${done === 1 ? 'chapter' : 'chapters'}.` }),
    h('ul', { class: 'voices' }, ...chars.map((c, i) => row(doc, c, i, voices[i]))),
    h('div', { class: 'cast-foot' },
      done < total ? h('button', { class: 'key', type: 'button', onclick: (e) => analyze(doc, done + 3, e.currentTarget) },
        `Read ${Math.min(3, total - done)} more ${total - done === 1 ? 'chapter' : 'chapters'}`) : null,
      h('button', { class: 'key', type: 'button', onclick: () => analyze(doc, done, null) }, 'Read again')),
    progressBox());
}

function row(doc, c, i, voice) {
  const { h, icon } = H.ui;
  const title = (voice && voice.title) || 'Voice';
  const count = c.count || 0;
  const desc = String(c.description || '').split(',').slice(0, 2).join(',').trim();
  const play = h('button', { class: 'key key--icon', type: 'button', 'aria-label': `Hear ${c.name}` }, icon('play', 'ico ico--fill'));
  play.addEventListener('click', () => preview(doc, i, play));
  return h('li', { class: 'voice' },
    h('button', { class: 'voice__pick', type: 'button', 'aria-label': `Change the voice of ${c.name}`, onclick: () => pickVoice(doc, c, i) },
      H.ui.fillFace(h('span', { class: 'vc-face' }), voice),
      h('span', { class: 'voice__txt' },
        h('span', { class: 'voice__name' }, h('span', { text: c.name })),
        h('span', { class: 'voice__tags', text: `${count} ${count === 1 ? 'line' : 'lines'} \u00b7 ${title}${desc ? `, ${desc}` : ''}` }))),
    h('div', { class: 'cast-acts' },
      play,
      h('button', { class: 'key key--icon', type: 'button', 'aria-label': `Change the voice of ${c.name}`, onclick: () => pickVoice(doc, c, i) }, icon('voice'))));
}

function progressBox() {
  const { h } = H.ui;
  const box = h('div', { class: 'job', hidden: true },
    h('div', { class: 'line' }, h('i')),
    h('p', { class: 'small muted', 'aria-live': 'polite' }));
  box.paint = (j) => {
    const bar = box.querySelector('.line > i');
    let p = Number(j.progress) || 0;
    if (p > 1) p /= 100;
    bar.style.width = `${Math.round((j.status === 'done' ? 1 : p) * 100)}%`;
    const step = { queued: 'Waiting to start', working: 'Working', done: 'Done', error: 'It did not work' }[j.status] || j.status;
    const text = box.querySelector('p');
    text.textContent = j.detail && j.status !== 'done' && j.status !== 'error' ? `${step}. ${j.detail}` : (j.status === 'error' ? j.detail || step : step);
    text.classList.toggle('import__err', j.status === 'error');
  };
  return box;
}

async function setEnabled(doc, want) {
  if (S.busy) return;
  S.busy = true;
  try {
    await H.api.put(`/api/cast/${enc(doc.id)}`, { enabled: want });
    H.ui.toast(want ? 'Characters speak in their own voices' : 'Back to one narrator');
    await reloadReader(doc);
    await paint(doc);
  } catch (e) {
    H.ui.toast(e.message);
  } finally {
    S.busy = false;
  }
}

function pickVoice(doc, c, i) {
  openVoicePicker({
    title: `${c.name}'s voice`, note: 'The narrator keeps reading everything outside the quotes.', current: c.voice,
    onPick: async (v) => {
      try {
        await H.api.put(`/api/cast/${enc(doc.id)}`, { character: i, voice: v.id });
        await reloadReader(doc);
        await paint(doc);
      } catch (e) { H.ui.toast(e.message); }
    },
  });
}

async function preview(doc, i, btn) {
  if (S.btn === btn) { stopPreview(); return; }
  stopPreview();
  if (!S.audio) { S.audio = new Audio(); S.audio.preload = 'none'; }
  try {
    const d = await H.api.get(`/api/cast/${enc(doc.id)}/preview/${i}`);
    S.audio.src = d.url;
    S.btn = btn;
    btn.classList.add('is-playing');
    setIcon(btn, 'pause');
    S.audio.onended = stopPreview;
    await S.audio.play();
  } catch (e) {
    stopPreview();
    H.ui.toast(e.message);
  }
}

function stopPreview() {
  if (S.audio) S.audio.pause();
  if (S.btn) { S.btn.classList.remove('is-playing'); setIcon(S.btn, 'play'); }
  S.btn = null;
}

async function analyze(doc, chapters, btn) {
  if (S.busy) return;
  const box = sheet().body.querySelector('.job');
  const bar = box && box.querySelector('.line > i');
  const text = box && box.querySelector('p');
  S.busy = true;
  if (btn) btn.disabled = true;
  if (box) { box.hidden = false; box.paint({ status: 'queued', progress: 0, detail: 'Queued' }); }
  try {
    const { job } = await H.api.post(`/api/cast/${enc(doc.id)}/analyze?chapters=${Math.max(1, chapters)}`);
    for (;;) {
      const j = await H.api.get(`/api/jobs/${enc(job)}`);
      if (box && box.paint) box.paint(j);
      if (j.status === 'done' || j.status === 'error') {
        if (j.status === 'error') throw new Error(j.detail || 'The analysis did not finish.');
        break;
      }
      await sleep(1500);
    }
    await reloadReader(doc);
    await paint(doc);
    H.ui.toast('Every character has a voice');
  } catch (e) {
    if (text) { text.textContent = e.message; text.classList.add('import__err'); }
    else H.ui.toast(e.message);
    if (bar) bar.style.width = '100%';
  } finally {
    S.busy = false;
    if (btn) btn.disabled = false;
  }
}

// The body changed (segments now carry roles), so the open reader has to read it again.
async function reloadReader(doc) {
  try {
    H.store.forgetDoc(doc.id);
    const R = H.reader && H.reader.R;
    if (R && R.id === doc.id) {
      R.doc = null;
      await H.reader.openReader(doc.id);
    }
  } catch { /* the reader picks the new body up the next time it opens */ }
}

// ---------------------------------------------------------------- the Contents tab

async function paintTab(box, doc) {
  const { h, icon } = H.ui;
  let view;
  try { view = await H.api.get(`/api/cast/${enc(doc.id)}`); } catch (e) {
    box.replaceChildren(h('p', { class: 'small import__err', text: e.message }));
    return;
  }
  const chars = (view.cast && view.cast.characters) || [];
  if (!chars.length) {
    box.replaceChildren(h('p', { class: 'sheet-msg small muted', text: 'No characters yet. Open this document\'s menu and choose Character voices.' }));
    return;
  }
  box.replaceChildren(h('ul', { class: 'toc' }, ...chars.map((c, i) => {
    const btn = h('button', { type: 'button', 'aria-label': `Hear ${c.name}` },
      h('span', {}, h('span', { class: 't', text: c.name }),
        h('span', { class: 'q', text: `${c.count || 0} ${(c.count || 0) === 1 ? 'line' : 'lines'}${c.description ? `, ${c.description}` : ''}` })),
      icon('play', 'ico ico--fill'));
    btn.addEventListener('click', () => preview(doc, i, btn));
    return h('li', {}, btn);
  })));
  if (!view.enabled) box.append(h('p', { class: 'small muted cast-note', text: 'Character voices are off for this book. Turn them on in This document.' }));
}
