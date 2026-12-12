// Translate: listen to a document in another language, or read the translation under each paragraph.
export default function init(host) {
  const { h, toast, makeSheet, openSheet, closeSheet } = host.ui;
  const { api, enc } = host;

  const alt = new Map();          // docId -> {lang, language, paras, titles, on}
  const T = { doc: '', mode: 'new', lang: '', chapters: 3, job: '', result: '' };
  let sheet = null, langs = null, langReq = null;

  // ---------------------------------------------------------------- languages
  function loadLangs() {
    if (langs) return Promise.resolve(langs);
    if (!langReq) {
      langReq = api.get('/api/translate/languages')
        .then((d) => { langs = (d && d.languages) || []; return langs; })
        .catch((e) => { langReq = null; throw e; });
    }
    return langReq;
  }

  function painter(bar, detail) {
    return (j) => {
      let p = Number(j.progress) || 0; if (p > 1) p /= 100;
      bar.style.width = `${Math.round((j.status === 'done' ? 1 : p) * 100)}%`;
      const step = j.status === 'done' ? 'Done' : j.status === 'error' ? 'It did not work' : 'Translating';
      detail.textContent = j.status === 'error' ? (j.detail || step) : j.detail ? `${step}. ${j.detail}` : step;
      detail.classList.toggle('import__err', j.status === 'error');
    };
  }

  async function poll(job, paint) {
    for (;;) {
      let j;
      try { j = await api.get(`/api/jobs/${enc(job)}`); } catch (e) { j = { status: 'error', detail: e.message }; }
      paint(j);
      if (j.status === 'done' || j.status === 'error') return j;
      await new Promise((r) => setTimeout(r, 1500));
    }
  }

  // ---------------------------------------------------------------- the sheet
  function paint(doc, nch) {
    const body = sheet.body;
    const sel = h('select', { class: 'well', id: 'trLang', 'aria-label': 'Language' },
      ...(langs || []).map((l) => h('option', { value: l.code, text: l.name })));
    const chap = h('select', { class: 'well', id: 'trChap', 'aria-label': 'Chapters to translate' },
      ...Array.from({ length: nch }, (_, k) => h('option', { value: String(k + 1), text: k ? `First ${k + 1} chapters` : 'First chapter' })));
    chap.value = String(Math.min(3, nch));
    const note = h('p', { class: 'small muted', id: 'trNote' });
    const bar = h('i', { id: 'trBar' });
    const detail = h('p', { class: 'small muted', id: 'trDetail', 'aria-live': 'polite' });
    const jobBox = h('div', { class: 'job', id: 'trJob', hidden: true }, h('div', { class: 'line' }, bar), detail);
    const go = h('button', { class: 'key key--ink key--wide', id: 'trGo', type: 'button', text: 'Translate' });
    const open = h('button', { class: 'key key--wide', id: 'trOpen', type: 'button', hidden: true, text: 'Open the translated copy' });
    const modeB = {};
    const modes = h('div', { class: 'seg seg--inline', role: 'radiogroup', 'aria-label': 'Result' },
      ...['new', 'bilingual'].map((m) => {
        const b = h('button', { class: 'seg__b', type: 'button', role: 'radio', 'aria-checked': String(m === T.mode), dataset: { mode: m } },
          m === 'new' ? 'New document' : 'Bilingual');
        b.addEventListener('click', () => setMode(m));
        modeB[m] = b;
        return b;
      }));

    function langInfo() { return (langs || []).find((l) => l.code === sel.value) || null; }
    function noteText() {
      const l = langInfo();
      if (!l) return 'Fish has no voice for that language yet.';
      const voice = (l.voice && l.voice.title) || 'a native voice';
      const last = +chap.value < nch ? ` The rest stays as it is.` : '';
      return T.mode === 'new'
        ? `Creates “${doc.title} (${l.name})” in your library, read by ${voice}.${last}`
        : `Puts a ${l.name} translation under each paragraph in this copy, read by you. Nothing new is voiced.${last}`;
    }
    function setMode(m) {
      T.mode = m;
      for (const k of Object.keys(modeB)) modeB[k].setAttribute('aria-checked', String(k === m));
      note.textContent = noteText();
    }
    function setLang() { T.lang = sel.value; note.textContent = noteText(); }

    sel.addEventListener('change', setLang);
    chap.addEventListener('change', () => { T.chapters = +chap.value; note.textContent = noteText(); });
    go.addEventListener('click', () => start(go, open, jobBox, bar, detail));
    open.addEventListener('click', () => { closeSheet(sheet.el); host.store.go(T.result); });

    body.replaceChildren(
      h('p', { class: 'small muted', text: 'Hear this document in another language.' }),
      h('label', { class: 'field' }, h('span', { text: 'Language' }), sel),
      modes,
      h('label', { class: 'field' }, h('span', { text: 'Chapters to translate' }), chap),
      note, jobBox, go, open);

    if (langs && langs.length) {
      const want = (navigator.language || '').split('-')[0];
      const pick = langs.find((l) => l.code === want) || langs.find((l) => l.code === 'es') || langs[0];
      sel.value = pick.code;
      T.lang = sel.value;
    }
    note.textContent = noteText();
    T.chapters = +chap.value;
  }

  async function start(go, open, jobBox, bar, detail) {
    if (!T.doc || !T.lang) { toast('Pick a language first.'); return; }
    go.disabled = true; open.hidden = true; jobBox.hidden = false;
    sheet.el.dataset.state = 'working'; delete sheet.el.dataset.result;
    const paintJob = painter(bar, detail);
    paintJob({ status: 'queued', progress: 0 });
    try {
      const r = await api.post(`/api/translate/${enc(T.doc)}`, { lang: T.lang, mode: T.mode, chapters: T.chapters });
      T.job = r.job; sheet.el.dataset.job = r.job;
      const j = await poll(r.job, paintJob);
      T.job = '';
      if (j.status === 'done' && j.result) {
        T.result = j.result;
        sheet.el.dataset.result = j.result;
        sheet.el.dataset.state = 'done';
        if (T.mode === 'new') { go.hidden = true; open.hidden = false; toast('The translated copy is ready'); }
        else {
          go.hidden = true;
          detail.textContent = 'Translation ready. In This document, choose Show translation.';
          toast('Translation ready', { action: 'Show', ms: 9000,
            onAction: () => { closeSheet(sheet.el); turnOn(T.doc, T.lang); } });
        }
      } else {
        sheet.el.dataset.state = 'error';
        go.disabled = false;
      }
    } catch (e) {
      sheet.el.dataset.state = 'error';
      paintJob({ status: 'error', detail: e.message });
      go.disabled = false;
    }
  }

  async function openSheetFor(doc) {
    if (!sheet) sheet = makeSheet('trSheet', 'Listen in another language');
    T.doc = doc.id; T.mode = 'new'; T.lang = ''; T.result = ''; T.job = '';
    sheet.el.dataset.doc = doc.id; sheet.el.dataset.state = 'loading';
    delete sheet.el.dataset.result; delete sheet.el.dataset.job;
    sheet.body.replaceChildren(h('p', { class: 'small muted' }, h('span', { class: 'spin' }), 'Reading the voices'));
    openSheet(sheet.el);
    let full;
    try {
      await loadLangs();
      full = await host.store.getDoc(doc.id);
    } catch (e) {
      sheet.body.replaceChildren(h('p', { class: 'import__err', text: e.message }));
      sheet.el.dataset.state = 'error';
      return;
    }
    const nch = Math.max(1, Math.min(60, (full.chapters || []).length || 1));
    if (!langs.length) {
      sheet.body.replaceChildren(h('p', { class: 'import__err', text: 'Fish is not listing any voices right now. Try again in a minute.' }));
      sheet.el.dataset.state = 'error';
      return;
    }
    paint(doc, nch);
    sheet.el.dataset.state = 'idle';
  }

  // ---------------------------------------------------------------- bilingual reading
  function clearAlt() {
    const box = document.querySelector('#text');
    if (!box) return;
    for (const el of box.querySelectorAll('.tr-alt')) el.remove();
    for (const el of box.querySelectorAll('.tr-has-alt')) el.classList.remove('tr-has-alt');
    box.classList.remove('tr-on');
  }

  function render() {
    const R = host.reader && host.reader.R;
    clearAlt();
    const st = R && R.id && alt.get(R.id);
    if (!st || !st.on) return;
    const box = document.querySelector('#text');
    if (!box) return;
    for (const el of box.querySelectorAll('.para')) {
      const text = st.paras[el.dataset.p];
      if (!text) continue;
      const head = el.classList.contains('para--h');
      el.after(h(head ? 'h4' : 'p',
        { class: `tr-alt${head ? ' tr-alt--h' : ''}`, lang: st.lang, dataset: { p: el.dataset.p } }, text));
      el.classList.add('tr-has-alt');
    }
    if (box.querySelector('.tr-alt')) box.classList.add('tr-on');
  }

  async function turnOn(docId, lang) {
    try {
      const d = await api.get(`/api/translate/${enc(docId)}/bilingual?lang=${enc(lang)}`);
      alt.set(docId, { lang: d.lang, language: d.language || d.lang, paras: d.paras || {}, titles: d.titles || {}, on: true });
      render();
      toast(`Showing ${d.language || d.lang}`);
      return true;
    } catch (e) { toast(e.message); return false; }
  }

  async function toggle(doc) {
    const st = alt.get(doc.id);
    if (st && st.on) { st.on = false; render(); toast('Translation hidden'); return; }
    if (st && Object.keys(st.paras).length) { st.on = true; render(); toast(`Showing ${st.language}`); return; }
    let lang = (st && st.lang) || '';
    if (!lang) {
      try {
        const d = await api.get(`/api/translate/${enc(doc.id)}/bilingual`);
        const avail = (d && d.available) || [];
        if (!avail.length) { toast('No translation yet. Use Listen in another language first.'); return; }
        lang = avail[0].lang;
      } catch (e) { toast(e.message); return; }
    }
    await turnOn(doc.id, lang);
  }

  // ---------------------------------------------------------------- slots
  host.add('docActions', {
    id: 'translate-listen', label: 'Listen in another language', order: 40, icon: 'globe2',
    sub: 'A translated copy with a native voice', when: ({ doc }) => !!doc,
    run: ({ doc }) => { openSheetFor(doc); },
  });

  host.add('docActions', {
    id: 'translate-show', label: 'Show translation', order: 41, icon: 'layers',
    sub: 'The translation under each paragraph', when: ({ doc }) => !!doc,
    run: ({ doc }) => { toggle(doc); },
  });

  host.bus.addEventListener('chapter', () => render());
  host.bus.addEventListener('opened', () => render());
}
