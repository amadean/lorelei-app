// Ask the book: a grounded assistant for the open document. Answers cite the page, citations jump
// the reader, and the same panel writes spoiler-free summaries (this chapter, so far, whole book).
const S = {
  doc: null, chapter: -1, turns: [], busy: false,
  audio: null, audioBtn: null, seq: 0, suggestFor: null,
};

const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

export default function init(host) {
  const { h, icon, toast, makeSheet, openSheet, closeSheet } = host.ui;
  const { api, enc } = host;
  let sheet = null, threadEl = null, chipsEl = null, sumEl = null, inputEl = null, askBtn = null;

  // ---------- helpers over the live reader ----------
  const R = () => host.reader && host.reader.R;
  const chapterIndex = () => {
    const r = R();
    if (!r || !r.doc) return 0;
    if (r.chap >= 0) return r.chap;
    const seg = r.doc.position && r.doc.position.seg;
    if (seg != null && r.segs && r.segs[seg] && r.chapters && r.chapters.length) {
      const para = r.segs[seg].para;
      let idx = 0;
      for (let i = 0; i < r.chapters.length; i++) {
        if (r.chapters[i].para <= para) idx = i;
        else break;
      }
      return idx;
    }
    return 0;
  };
  const posSeg = () => {
    const p = host.player;
    if (p && p.cur >= 0) return p.cur;
    const r = R();
    return (r && r.doc && r.doc.position && r.doc.position.seg) || 0;
  };
  const where = (para) => {
    const r = R();
    if (!r || !r.chapters || !r.chapters.length) return '';
    let title = r.chapters[0].title || '';
    for (const c of r.chapters) { if (c.para <= para) title = c.title || ''; else break; }
    if (r.doc && title.trim().toLowerCase() === String(r.doc.title || '').trim().toLowerCase()) return 'The opening';
    return title;
  };

  // ---------- the panel ----------
  function ensure() {
    if (sheet) return sheet;
    sheet = makeSheet('askSheet', 'Ask the book');
    threadEl = h('ol', { class: 'ask__thread', 'aria-live': 'polite' });
    chipsEl = h('div', { class: 'ask__chips' });
    sumEl = h('div', { class: 'ask__summary', hidden: true });
    const scopes = h('div', { class: 'ask__scopes' },
      scopeButton('This chapter', 'chapter'),
      scopeButton('So far', 'sofar'),
      scopeButton('Whole book', 'book'));
    sheet.body.append(scopes, sumEl, threadEl, chipsEl);
    inputEl = h('input', { class: 'well', type: 'text', placeholder: 'Ask about this book',
      'aria-label': 'Your question about this book', autocomplete: 'off', enterkeyhint: 'send' });
    askBtn = h('button', { class: 'key key--ink ask__send', type: 'submit' }, icon('ask'), h('span', { text: 'Ask' }));
    const form = h('form', { class: 'ask__form', onsubmit: (e) => { e.preventDefault(); submit(); } }, inputEl, askBtn);
    sheet.el.append(h('div', { class: 'ask__foot' }, form));
    sheet.el.addEventListener('close', stopAudio);
    return sheet;
  }

  function scopeButton(label, scope) {
    const b = h('button', { class: 'key chip', type: 'button', text: label });
    b.addEventListener('click', () => summarize(scope, b));
    return b;
  }

  function resetThread() {
    threadEl.replaceChildren(h('li', { class: 'ask__hint small muted', text: 'Answers come only from this book.' }));
  }

  function open(doc) {
    if (!doc) return;
    ensure();
    if (S.doc !== doc.id) {
      S.doc = doc.id;
      S.turns = [];
      S.suggestFor = null;
      resetThread();
      sumEl.hidden = true;
      sumEl.replaceChildren();
    }
    sheet.head.replaceChildren(h('span', { text: 'Ask the book' }), h('span', { class: 'muted small', text: doc.title }));
    openSheet(sheet.el);
    if (!S.turns.length) loadSuggestions(); else chipsEl.replaceChildren();
    setTimeout(() => { try { inputEl.focus({ preventScroll: true }); } catch { /* fine */ } }, 80);
  }

  // ---------- asking ----------
  function submit() {
    const q = (inputEl.value || '').trim();
    if (!q || S.busy) return;
    inputEl.value = '';
    ask(q);
  }

  async function ask(question) {
    if (!S.doc || S.busy) return;
    S.busy = true;
    askBtn.disabled = true;
    const hint = threadEl.querySelector('.ask__hint');
    if (hint) hint.remove();
    chipsEl.replaceChildren();
    const turn = h('li', { class: 'ask__turn' }, h('p', { class: 'ask__q', text: question }));
    const wait = h('p', { class: 'small muted ask__wait' }, h('span', { class: 'spin' }), 'Reading the book');
    turn.append(wait);
    threadEl.append(turn);
    turn.scrollIntoView({ block: 'nearest', behavior: 'smooth' });
    const history = S.turns.slice(-6);
    S.turns.push({ role: 'user', content: question });
    try {
      const d = await api.post(`/api/ask/${enc(S.doc)}`, { question, history, position_seg: posSeg() });
      wait.remove();
      paintAnswer(turn, d);
      S.turns.push({ role: 'assistant', content: d.answer });
    } catch (e) {
      wait.remove();
      turn.append(h('p', { class: 'small import__err', text: e.message }));
    } finally {
      S.busy = false;
      askBtn.disabled = false;
      turn.scrollIntoView({ block: 'nearest', behavior: 'smooth' });
    }
  }

  function paintAnswer(turn, d) {
    const box = h('div', { class: 'ask__a' }, h('p', { class: 'ask__text', text: d.answer }));
    const acts = h('div', { class: 'ask__acts' });
    if (!d.not_in_text) acts.append(listenButton(d.answer));
    if (d.goto && d.goto.seg != null) {
      const go = h('button', { class: 'key chip', type: 'button' }, icon('book'), h('span', { text: 'Take me there' }));
      go.addEventListener('click', () => jump(d.goto.seg));
      acts.append(go);
    }
    if (acts.children.length) box.append(acts);
    if (d.citations && d.citations.length) {
      const cites = h('div', { class: 'ask__cites' });
      for (const c of d.citations) {
        const b = h('button', { class: 'ask__cite', type: 'button', title: 'Go to this passage' },
          h('span', { class: 'ask__quote', text: `“${c.quote}”` }),
          h('span', { class: 'ask__where small muted' }, icon('book'),
            h('span', { text: where(c.para) || 'In this book' })));
        b.addEventListener('click', () => jump(c.seg));
        cites.append(b);
      }
      box.append(cites);
    }
    turn.append(box);
  }

  function jump(seg) {
    if (seg == null) return;
    closeSheet(sheet.el);
    host.reader.goSeg(seg);
    toast('Back to the page');
  }

  // ---------- spoken answers ----------
  function listenButton(text) {
    const b = h('button', { class: 'key chip ask__listen', type: 'button' }, icon('play'), h('span', { text: 'Listen' }));
    b.addEventListener('click', () => speak(text, b));
    return b;
  }

  function paintListen(btn, on) {
    if (!btn) return;
    btn.replaceChildren(icon(on ? 'pause' : 'play'), h('span', { text: on ? 'Stop' : 'Listen' }));
    btn.classList.toggle('is-playing', on);
  }

  function stopAudio() {
    if (S.audio) { S.audio.pause(); }
    paintListen(S.audioBtn, false);
    S.audioBtn = null;
  }

  async function speak(text, btn) {
    if (S.audioBtn === btn && S.audio && !S.audio.paused) { stopAudio(); return; }
    stopAudio();
    const seq = ++S.seq;
    paintListen(btn, false);
    btn.disabled = true;
    try {
      const d = await api.post(`/api/ask/${enc(S.doc)}/speak`, { text });
      if (seq !== S.seq) return;
      const a = S.audio || (S.audio = new Audio());
      a.src = d.url;
      a.onended = () => { if (S.audioBtn === btn) { paintListen(btn, false); S.audioBtn = null; } };
      S.audioBtn = btn;
      paintListen(btn, true);
      await a.play();
    } catch (e) {
      toast(e.message);
      paintListen(btn, false);
    } finally {
      btn.disabled = false;
    }
  }

  // ---------- summaries ----------
  async function summarize(scope, btn) {
    if (!S.doc) return;
    const chapter = chapterIndex();
    sumEl.hidden = false;
    sumEl.replaceChildren(h('p', { class: 'small muted ask__wait' }, h('span', { class: 'spin' }),
      scope === 'book' ? 'Reading the whole book' : scope === 'sofar' ? 'Reading up to here' : 'Reading this chapter'));
    sumEl.scrollIntoView({ block: 'nearest', behavior: 'smooth' });
    if (btn) btn.disabled = true;
    try {
      const r = await api.post(`/api/ask/${enc(S.doc)}/summary`, { scope, chapter, position_seg: posSeg() });
      if (r.summary) { paintSummary(r.summary, r.label); return; }
      const j = await pollJob(r.job, (job) => {
        const p = Math.round((job.progress || 0) * 100);
        sumEl.replaceChildren(h('p', { class: 'small muted ask__wait' }, h('span', { class: 'spin' }),
          `${job.detail || 'Working'}${p > 2 && p < 100 ? ` · ${p}%` : ''}`));
      });
      if (j.status === 'error') throw new Error(j.detail || 'The summary did not work.');
      paintSummary(j.result, r.label);
    } catch (e) {
      sumEl.replaceChildren(h('p', { class: 'small import__err', text: e.message }));
    } finally {
      if (btn) btn.disabled = false;
    }
  }

  async function pollJob(job, paint) {
    for (let i = 0; i < 300; i++) {
      const j = await api.get(`/api/jobs/${enc(job)}`);
      paint(j);
      if (j.status === 'done' || j.status === 'error') return j;
      await sleep(1200);
    }
    throw new Error('The summary is taking too long.');
  }

  function paintSummary(text, label) {
    sumEl.hidden = false;
    const hint = threadEl.querySelector('.ask__hint');
    if (hint) hint.remove();
    if (label) sumEl.title = label;
    sumEl.replaceChildren(h('p', { class: 'ask__sum', text }), h('div', { class: 'ask__acts' }, listenButton(text)));
    sumEl.scrollIntoView({ block: 'nearest', behavior: 'smooth' });
  }

  // ---------- suggested questions ----------
  async function loadSuggestions() {
    const doc = S.doc;
    const chapter = chapterIndex();
    if (S.suggestFor === `${doc}:${chapter}`) return;
    S.suggestFor = `${doc}:${chapter}`;
    try {
      const d = await api.get(`/api/ask/${enc(doc)}/suggest?chapter=${chapter}&position_seg=${posSeg()}`);
      if (S.doc !== doc || S.turns.length || !d.questions || !d.questions.length) return;
      chipsEl.replaceChildren(...d.questions.map((q) => {
        const b = h('button', { class: 'key chip', type: 'button', text: q });
        b.addEventListener('click', () => { inputEl.value = q; ask(q); inputEl.value = ''; });
        return b;
      }));
    } catch { /* suggestions are a convenience, never an error */ }
  }

  // ---------- registration ----------
  host.add('readerButtons', {
    id: 'ask', label: 'Ask the book', icon: 'ask', order: 40,
    when: ({ doc }) => !!doc,
    run: ({ doc }) => open(doc),
  });
  host.add('docActions', {
    id: 'ask-summary', label: 'Summarize', sub: 'This chapter, so far, or the whole book',
    icon: 'text', order: 60,
    when: ({ doc }) => !!doc,
    run: ({ doc }) => { open(doc); summarize('chapter'); },
  });
  host.bus.addEventListener('opened', () => {
    const r = R();
    if (r && r.doc && S.doc === r.doc.id) S.suggestFor = null;
  });
}
