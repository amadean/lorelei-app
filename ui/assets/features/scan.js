// Scan pages: photographs of printed pages become one document, in the order you shot them.
//
// Phone: "Take photo" opens the camera straight away (capture=environment) and each shot is
// appended to the page list. Desktop: pick files or drop them on the panel. Pages can be
// reordered and removed before the document is built; the backend does the straightening,
// OCR and paragraph rebuild, and the new document opens in the reader when it is ready.

const MAX_PAGES = 50;
const IMAGE = /^image\//;
const PDF = /pdf$/;

export default function init(host) {
  const { h, icon, toast, makeSheet, openSheet, closeSheet } = host.ui;
  const { api, enc } = host;

  const sheet = makeSheet('scanSheet', 'Scan pages');
  const S = { pages: [], busy: false, job: null, langs: null, timer: 0 };

  // ---------- markup ----------
  const camInput = h('input', { class: 'sr', type: 'file', accept: 'image/*', capture: 'environment', multiple: true, 'aria-label': 'Take a photo of a page' });
  const fileInput = h('input', { class: 'sr', type: 'file', accept: 'image/*,application/pdf', multiple: true, 'aria-label': 'Choose page images or a PDF' });

  const camPick = h('label', { class: 'key key--wide scan__cam' }, camInput, icon('camera'), h('span', { text: 'Take photo' }));
  const filePick = h('label', { class: 'key key--wide' }, fileInput, icon('folder'), h('span', { text: 'Choose files' }));

  const list = h('ol', { class: 'scan__pages', id: 'scanPages' });
  const note = h('p', { class: 'small muted scan__note', hidden: true });
  const step = h('p', { class: 'small muted', id: 'scanStep', role: 'status', 'aria-live': 'polite' });
  const bar = h('i');
  const prog = h('div', { class: 'scan__prog', hidden: true },
    h('div', { class: 'line', role: 'progressbar', 'aria-label': 'Scanning', 'aria-valuemin': 0, 'aria-valuemax': 100 }, bar), step);
  const err = h('p', { class: 'import__err', hidden: true });
  const go = h('button', { class: 'key key--ink key--wide', type: 'button', disabled: true }, icon('text'), h('span', { text: 'Create document' }));
  const clear = h('button', { class: 'key', type: 'button', hidden: true }, 'Clear');

  sheet.body.append(
    h('p', { class: 'small muted', text: 'Add pages in reading order: take photos, choose files, or drop them here. Up to 50 pages, or a PDF of scans.' }),
    h('div', { class: 'scan__pick' }, camPick, filePick),
    list,
    note,
    h('div', { class: 'scan__foot' }, go, clear),
    prog,
    err,
  );

  // A phone gets the camera button; a desktop does not, so the row stays one line.
  const isPhone = () => matchMedia('(pointer: coarse)').matches;

  // ---------- page list ----------
  function paint() {
    list.replaceChildren(...S.pages.map((p, i) => row(p, i)));
    list.hidden = !S.pages.length;
    go.disabled = !S.pages.length || S.busy;
    clear.hidden = !S.pages.length || S.busy;
    const n = S.pages.length;
    go.querySelector('span').textContent = n > 1 ? `Create document from ${n} pages` : 'Create document';
  }

  function row(p, i) {
    const thumb = p.url
      ? h('img', { class: 'scan__thumb', src: p.url, alt: '', loading: 'lazy', decoding: 'async' })
      : h('span', { class: 'scan__thumb scan__thumb--pdf' }, icon('file'));
    const up = h('button', { class: 'key key--sq', type: 'button', 'aria-label': `Move page ${i + 1} earlier`, disabled: i === 0, onclick: () => move(i, -1) }, icon('prev'));
    const down = h('button', { class: 'key key--sq', type: 'button', 'aria-label': `Move page ${i + 1} later`, disabled: i === S.pages.length - 1, onclick: () => move(i, 1) }, icon('next'));
    const del = h('button', { class: 'key key--sq scan__del', type: 'button', 'aria-label': `Remove page ${i + 1}`, onclick: () => drop(i) }, icon('x'));
    return h('li', { class: 'scan__page', dataset: { i: String(i) } }, thumb,
      h('div', { class: 'scan__meta' }, h('p', { class: 'scan__name', text: p.name || `Page ${i + 1}` }),
        h('p', { class: 'small muted', text: `Page ${i + 1}` })),
      h('div', { class: 'scan__row-acts' }, up, down, del));
  }

  function move(i, by) {
    const j = i + by;
    if (j < 0 || j >= S.pages.length) return;
    [S.pages[i], S.pages[j]] = [S.pages[j], S.pages[i]];
    paint();
    const el = list.querySelector(`[data-i="${j}"] button`);
    if (el) el.focus({ preventScroll: true });
  }

  function drop(i) {
    const [gone] = S.pages.splice(i, 1);
    if (gone && gone.url) URL.revokeObjectURL(gone.url);
    paint();
  }

  function add(files) {
    if (S.busy) return;
    const take = [];
    for (const f of files) {
      if (!(IMAGE.test(f.type) || PDF.test(f.type) || /\.(png|jpe?g|webp|tiff?|bmp|gif|pdf)$/i.test(f.name))) continue;
      if (S.pages.length + take.length >= MAX_PAGES) { toast(`A scan holds up to ${MAX_PAGES} pages.`); break; }
      take.push(f);
    }
    if (!take.length) { toast('Those files are not page images or a PDF.'); return; }
    for (const f of take) {
      const isPdf = PDF.test(f.type) || /\.pdf$/i.test(f.name);
      S.pages.push({ file: f, name: f.name || 'Page', url: isPdf ? '' : URL.createObjectURL(f), pdf: isPdf });
    }
    err.hidden = true;
    paint();
  }

  // ---------- drop zone ----------
  const hasFiles = (e) => e.dataTransfer && [...e.dataTransfer.types].includes('Files');
  sheet.body.addEventListener('dragenter', (e) => { if (!hasFiles(e)) return; e.preventDefault(); e.stopPropagation(); sheet.body.classList.add('is-over'); });
  sheet.body.addEventListener('dragover', (e) => { if (!hasFiles(e)) return; e.preventDefault(); e.stopPropagation(); });
  sheet.body.addEventListener('dragleave', (e) => { if (!hasFiles(e)) return; e.stopPropagation(); if (!sheet.body.contains(e.relatedTarget)) sheet.body.classList.remove('is-over'); });
  sheet.body.addEventListener('drop', (e) => {
    if (!hasFiles(e)) return;
    e.preventDefault(); e.stopPropagation();
    sheet.body.classList.remove('is-over');
    add([...e.dataTransfer.files]);
  });

  camInput.addEventListener('change', () => { add([...camInput.files]); camInput.value = ''; });
  fileInput.addEventListener('change', () => { add([...fileInput.files]); fileInput.value = ''; });

  // ---------- build ----------
  function reset() {
    clearTimeout(S.timer);
    for (const p of S.pages) if (p.url) URL.revokeObjectURL(p.url);
    S.pages = []; S.busy = false; S.job = null;
    err.hidden = true; prog.hidden = true; bar.style.width = '0%'; step.textContent = '';
    paint();
  }

  clear.addEventListener('click', reset);
  sheet.el.addEventListener('close', reset);

  async function create() {
    if (!S.pages.length || S.busy) return;
    S.busy = true; err.hidden = true; prog.hidden = false; step.textContent = 'Uploading pages';
    bar.style.width = '4%';
    paint();
    const fd = new FormData();
    for (const p of S.pages) fd.append('files', p.file, p.name || 'page');
    let job;
    try {
      const r = await api.post('/api/scan', fd);
      job = r && r.job;
      if (!job) throw new Error('The scan did not start.');
      S.job = job;
      step.textContent = r.pages ? `Reading ${r.pages} page${r.pages > 1 ? 's' : ''}` : 'Reading pages';
    } catch (e) {
      fail(e.message);
      return;
    }
    poll(job);
  }

  function fail(message) {
    S.busy = false;
    err.textContent = message;
    err.hidden = false;
    prog.hidden = true;
    paint();
  }

  async function poll(job) {
    for (;;) {
      let j;
      try { j = await api.get(`/api/jobs/${enc(job)}`); }
      catch (e) { fail(e.message); return; }
      if (!S.busy) return; // the sheet was cleared or closed
      const p = Math.max(0, Math.min(1, Number(j.progress) || 0));
      bar.style.width = `${Math.round((j.status === 'done' ? 1 : p) * 100)}%`;
      step.textContent = j.status === 'error' ? 'It did not work' : (j.detail || 'Reading pages');
      if (j.status === 'done') {
        const id = (j.result || '').trim();
        closeSheet(sheet.el);
        toast('Scanned document added', { action: 'Open', ms: 6000, onAction: () => { location.hash = `#/read/${enc(id)}`; } });
        if (id) location.hash = `#/read/${enc(id)}`;
        return;
      }
      if (j.status === 'error') { fail(j.detail || 'The scan did not work.'); return; }
      await new Promise((r) => { S.timer = setTimeout(r, 1200); });
    }
  }

  go.addEventListener('click', create);

  // ---------- languages ----------
  async function loadLangs() {
    if (S.langs) return;
    try {
      const d = await api.get('/api/scan/langs');
      S.langs = d || {};
    } catch { S.langs = {}; return; }
    const langs = S.langs.langs || [];
    if (!langs.length) {
      note.textContent = 'No text recognition language is installed on the server.';
      note.hidden = false;
    } else if (langs.length === 1 && langs[0] === 'eng') {
      note.textContent = 'Text is recognised in English only; other languages are not installed on this server.';
      note.hidden = false;
    }
  }

  function open() {
    camPick.hidden = !isPhone();
    paint();
    openSheet(sheet.el);
    loadLangs();
  }

  host.add('importButtons', {
    id: 'scan', label: 'Scan pages', sub: 'Photograph a printed page', icon: 'camera', order: 40, run: open,
  });
}
