// Pronunciations: right-click (or long-press) a word to fix how the voice says it.
//
// The sheet asks for a respelling, previews the sentence through the backend, and saves
// either to the shared lexicon ("Everywhere", which re-voices this passage at once) or to
// this book alone. The Contents sheet gets a "Names" tab listing the words this book makes
// hard to say.
const EDGE = /^[^\p{L}\p{N}]+|[^\p{L}\p{N}]+$/gu;
const clean = (w) => String(w || '').replace(EDGE, '').trim();
const enc = encodeURIComponent;

let audio = null;

// One hidden element for every preview, so a second preview replaces the first.
// It lives inside the open sheet: the page behind a modal dialog is inert, and media
// in an inert subtree does not play.
function el() {
  if (!audio) {
    audio = document.createElement('audio');
    audio.id = 'pronAudio';
    audio.hidden = true;
    audio.preload = 'auto';
  }
  const where = document.querySelector('dialog[open]') || document.body;
  if (audio.parentElement !== where) where.append(audio);
  return audio;
}

function stopAudio() {
  if (!audio) return;
  try { audio.pause(); } catch { /* already gone */ }
}

function play(url) {
  const a = el();
  try { a.pause(); } catch { /* nothing playing */ }
  a.src = url;
  a.currentTime = 0;
  a.play().catch(() => { /* the sheet stays usable if the browser blocks it */ });
  return a;
}

// The sentence that holds the word, so the preview sounds like the book.
function sentenceAt(text, off) {
  const t = String(text || '');
  if (!t) return '';
  const stops = '.!?\u2026\n';
  let s = Math.max(0, Math.min(off || 0, t.length - 1));
  while (s > 0 && !stops.includes(t[s - 1]) && (off || 0) - s < 280) s -= 1;
  let e = Math.max(off || 0, s);
  while (e < t.length && !stops.includes(t[e]) && e - (off || 0) < 280) e += 1;
  if (e < t.length && '.!?'.includes(t[e])) e += 1;
  return t.slice(s, e).trim();
}

export default function init(host) {
  const { h, icon, toast, makeSheet } = host.ui;
  const api = host.api;

  // ---------- re-voice the passage that is playing ----------
  function revoice(ctx) {
    const reader = host.reader, player = host.player;
    const R = reader && reader.R;
    if (!R || !R.doc || R.id !== ctx.doc.id) return;
    player.clearCache();
    if (ctx.p != null) {
      const span = document.querySelector(`.para[data-p="${ctx.p}"] .w[data-o="${ctx.off}"]`);
      reader.seekChar(ctx.p, ctx.off, span || null);
      return;
    }
    const i = R.segs.findIndex((s) => R.paras[s.para].text.slice(s.o, s.o + s.n).includes(ctx.word));
    if (i >= 0) reader.goSeg(i, { play: true });
  }

  // ---------- the sheet ----------
  function openFix(opts) {
    const word = clean(opts.word);
    if (!word) return;
    for (const d of document.querySelectorAll('dialog[open]')) d.close();
    const sheet = makeSheet('pronSheet', 'Fix pronunciation');
    sheet.head.textContent = 'Fix pronunciation';
    const body = sheet.body;
    body.replaceChildren();
    sheet.el.onclose = stopAudio;

    let scope = 'all';
    const status = h('p', { class: 'small muted pron-status', role: 'status', 'aria-live': 'polite', text: '' });
    const note = h('p', { class: 'small muted', text: 'Used in every book. This passage is voiced again now.' });
    const input = h('input', { class: 'well', type: 'text', placeholder: 'Fill-bee', 'aria-label': 'Say it as',
      autocomplete: 'off', spellcheck: 'false' });
    const bAll = h('button', { type: 'button', 'aria-selected': 'true', text: 'Everywhere' });
    const bBook = h('button', { type: 'button', 'aria-selected': 'false', text: 'This book only' });
    const scopeBox = h('div', { class: 'pron-scope', role: 'tablist', 'aria-label': 'Where to use it' }, bAll, bBook);
    function pick(v) {
      scope = v;
      bAll.setAttribute('aria-selected', String(v === 'all'));
      bBook.setAttribute('aria-selected', String(v === 'book'));
      note.textContent = v === 'all' ? 'Used in every book. This passage is voiced again now.'
        : 'Kept with this book. Only this book is voiced with it.';
    }
    bAll.addEventListener('click', () => pick('all'));
    bBook.addEventListener('click', () => pick('book'));

    const previewBtn = h('button', { class: 'key', type: 'button' }, icon('play'), h('span', { text: 'Preview' }));
    const saveBtn = h('button', { class: 'key key--ink', type: 'button', text: 'Save' });

    previewBtn.addEventListener('click', async () => {
      const say = input.value.trim() || word;
      previewBtn.disabled = true;
      status.classList.remove('import__err');
      status.textContent = 'Recording the sentence';
      try {
        const d = await api.post('/api/pronounce/preview',
          { doc: opts.doc.id, text: opts.sentence || word, word, say });
        play(d.url);
        status.textContent = d.changed ? 'Playing it with the new sound' : 'Playing it as it is now';
      } catch (e) {
        status.classList.add('import__err');
        status.textContent = e.message;
      } finally { previewBtn.disabled = false; }
    });

    async function save() {
      const say = input.value.trim();
      if (!say) { input.focus(); status.textContent = 'Write how it should sound first.'; return; }
      saveBtn.disabled = true;
      status.classList.remove('import__err');
      try {
        if (scope === 'all') {
          const d = await api.put('/api/pronounce/global', { word, say });
          if (d && d.lexicon) host.store.S.lexicon = d.lexicon;
          toast(`"${word}" is said "${say}" everywhere`);
          revoice({ ...opts, word });
        } else {
          await api.put(`/api/pronounce/${enc(opts.doc.id)}/book`, { word, say });
          toast(`"${word}" is saved for this book`);
          revoice({ ...opts, word });
        }
        sheet.el.close();
      } catch (e) {
        status.classList.add('import__err');
        status.textContent = e.message;
      } finally { saveBtn.disabled = false; }
    }
    saveBtn.addEventListener('click', save);
    input.addEventListener('keydown', (e) => { if (e.key === 'Enter') { e.preventDefault(); save(); } });

    // Show the respelling already in use, if there is one.
    api.get(`/api/pronounce/${enc(opts.doc.id)}/lexicon`).then((d) => {
      const cur = (d.book && d.book[word]) || (d.global && d.global[word]);
      if (cur && !input.value) {
        input.value = cur;
        if (d.global && d.global[word]) pick('all');
        else if (d.book && d.book[word]) pick('book');
      }
    }).catch(() => {});

    body.append(
      h('div', { class: 'pron-form' },
        h('p', { class: 'pron-word', text: word }),
        h('label', { class: 'field' }, h('span', { text: 'Say it as' }), input),
        h('p', { class: 'small muted pron-hint', text: 'Write it the way it should sound. Hyphens split the syllables.' }),
        scopeBox,
        note,
        h('div', { class: 'pron-actions' }, previewBtn, saveBtn),
        status));
    host.ui.openSheet(sheet.el);
    input.focus({ preventScroll: true });
  }

  // ---------- reader word menu ----------
  host.add('wordActions', {
    id: 'pronounce',
    order: 30,
    icon: 'voice',
    label: (ctx) => `Fix pronunciation of "${clean(ctx.word)}"`,
    when: (ctx) => !!ctx.doc && /\p{L}/u.test(clean(ctx.word || '')),
    run: (ctx) => openFix({ doc: ctx.doc, word: ctx.word, sentence: sentenceAt(ctx.text, ctx.off), p: ctx.p, off: ctx.off }),
  });

  // ---------- Contents: the names and odd words of this book ----------
  function row(doc, it) {
    const playBtn = h('button', { class: 'pron-b pron-b--icon', type: 'button', 'aria-label': `Play ${it.word}`, title: 'Play it' },
      icon('play'));
    playBtn.addEventListener('click', async () => {
      playBtn.disabled = true;
      try {
        const d = await api.post('/api/pronounce/preview', { doc: doc.id, text: it.sample, word: it.word, say: '' });
        play(d.url);
      } catch (e) { toast(e.message); } finally { playBtn.disabled = false; }
    });
    const fixBtn = h('button', { class: 'pron-b', type: 'button', text: 'Fix' });
    fixBtn.addEventListener('click', () => openFix({ doc, word: it.word, sentence: it.sample }));
    return h('div', { class: 'pron-row' },
      h('div', { class: 'pron-row__t' },
        h('b', { text: it.word }),
        h('span', { class: 'small muted', text: `${it.reason}, ${it.count} ${it.count === 1 ? 'time' : 'times'}` })),
      playBtn, fixBtn);
  }

  async function renderNames(box, doc) {
    box.replaceChildren(h('p', { class: 'small muted', text: 'Reading the book for names' }));
    let items = [];
    try {
      const d = await api.get(`/api/pronounce/${enc(doc.id)}/candidates`);
      items = (d && d.items) || [];
    } catch (e) {
      box.replaceChildren(h('p', { class: 'small import__err', text: e.message }));
      return;
    }
    if (!items.length) {
      box.replaceChildren(h('p', { class: 'small muted', text: 'Nothing here needs fixing.' }));
      return;
    }
    const list = h('div', { class: 'pron-list' });
    for (const it of items) list.append(row(doc, it));
    box.replaceChildren(list);
  }

  host.add('tocTabs', {
    id: 'pronounce',
    label: 'Names',
    order: 40,
    render: (box, { doc }) => renderNames(box, doc),
  });
  document.addEventListener('close', (e) => {
    if (e.target && e.target.id === 'tocSheet') stopAudio();
  }, true);
}
