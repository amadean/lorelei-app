// Up next: a shared play queue, continuous listening and "this continues that" offers.
//
// The queue itself is server-side (/api/queue), so it follows the listener across devices.
// Autoplay is the switch on the Up next page; when a document finishes we count down 5 s
// (cancellable) and open the next item, or offer the next part of the same series.
export default function init(host) {
  const { h, icon, toast, cover } = host.ui;

  const api = host.api;
  const COUNTDOWN = 5;
  let sleepAt = 0;

  // ---------------------------------------------------------------- actions

  async function enqueue(doc, position, quiet = false) {
    try {
      await api.post('/api/queue', { doc: doc.id, position });
      if (!quiet) toast(position === 'next' ? 'Playing next' : 'Added to Up next');
    } catch (e) {
      toast(e.message || 'Could not add that to the queue.');
    }
  }

  host.add('libraryDocActions', {
    id: 'queue', label: 'Play next', sub: 'Right after the current item', icon: 'next', order: 20,
    when: ({ doc }) => !!doc, run: ({ doc }) => enqueue(doc, 'next'),
  });
  host.add('libraryDocActions', {
    id: 'queue-end', label: 'Add to queue', sub: 'At the end of Up next', icon: 'list', order: 21,
    when: ({ doc }) => !!doc, run: ({ doc }) => enqueue(doc, 'end'),
  });
  host.add('docActions', {
    id: 'queue', label: 'Add to queue', sub: 'Keep listening after this', icon: 'list', order: 20,
    when: ({ doc }) => !!doc, run: ({ doc }) => enqueue(doc, 'end'),
  });

  // ---------------------------------------------------------------- the page

  const page = { box: null };

  function rowFor(item, i, total, refresh) {
    const go = () => host.store.go(item.doc);
    const move = async (delta) => {
      const q = await api.get('/api/queue');
      const docs = q.items.map((it) => it.doc);
      const j = i + delta;
      if (j < 0 || j >= docs.length) return;
      [docs[i], docs[j]] = [docs[j], docs[i]];
      try { await api.put('/api/queue', { docs }); } catch (e) { toast(e.message); }
      await refresh();
    };
    const up = h('button', { class: 'key queue__move', type: 'button', 'aria-label': `Move ${item.title} up`, title: 'Move up', disabled: i === 0, onclick: (e) => { e.stopPropagation(); move(-1); } }, h('span', { text: 'Up' }));
    const down = h('button', { class: 'key queue__move', type: 'button', 'aria-label': `Move ${item.title} down`, title: 'Move down', disabled: i === total - 1, onclick: (e) => { e.stopPropagation(); move(1); } }, h('span', { text: 'Down' }));
    const del = h('button', { class: 'key key--icon slip__del', type: 'button', 'aria-label': `Remove ${item.title} from Up next`, onclick: async (e) => {
      e.stopPropagation();
      try { await api.del(`/api/queue/${encodeURIComponent(item.doc)}`); } catch (err) { toast(err.message); }
      await refresh();
    } }, icon('x'));
    return h('li', { class: 'slip queue__row', dataset: { doc: item.doc } },
      h('button', { class: 'slip__btn', type: 'button', 'aria-label': `Open ${item.title}`, onclick: go }),
      cover(item),
      h('div', { class: 'slip__body' },
        h('p', { class: 'slip__title', text: item.title || 'Untitled' }),
        h('p', { class: 'slip__by' }, h('span', { text: i === 0 ? 'Next up' : (!item.minutes || item.minutes < 1 ? 'Under a minute' : `${Math.round(item.minutes)} min`) })),
        h('p', { class: 'slip__meta small muted', text: item.author || '' })),
      h('div', { class: 'slip__end queue__end' }, up, down, del));
  }

  async function renderPage(box) {
    page.box = box;
    let q;
    try { q = await api.get('/api/queue'); } catch (e) {
      box.replaceChildren(h('p', { class: 'import__err', text: e.message }));
      return;
    }
    const refresh = () => renderPage(box);
    const list = q.items.length
      ? h('ol', { class: 'stack queue__list' }, q.items.map((it, i) => rowFor(it, i, q.items.length, refresh)))
      : h('p', { class: 'small muted queue__empty', text: 'Nothing queued yet. Use “Play next” or “Add to queue” on any book.' });
    const auto = h('input', { class: 'switch', type: 'checkbox', id: 'queueAutoplay', checked: q.autoplay });
    auto.addEventListener('change', async () => {
      try { await api.put('/api/queue', { autoplay: auto.checked }); } catch (e) { toast(e.message); auto.checked = !auto.checked; }
    });
    const clear = h('button', { class: 'key', type: 'button', onclick: async () => {
      try { await api.del('/api/queue'); } catch (e) { toast(e.message); }
      await refresh();
    } }, icon('trash'), h('span', { text: 'Clear' }));
    box.replaceChildren(
      h('div', { class: 'queue__head' },
        h('div', {},
          h('h2', { class: 'h2', text: 'Up next' }),
          h('p', { class: 'small muted', text: q.count ? `${q.count} ${q.count === 1 ? 'item' : 'items'} waiting` : 'The queue is empty' })),
        q.items.length ? clear : null),
      h('label', { class: 'row queue__auto' },
        h('span', {}, 'Autoplay', h('span', { class: 'small muted', text: 'Start the next item when this one ends' })),
        auto),
      list);
  }

  host.add('views', {
    id: 'queue', title: 'Up next', nav: 'Up next',
    render: (box) => renderPage(box),
  });

  // ---------------------------------------------------------------- continuous listening

  const waitOpened = (ms = 20000) => new Promise((resolve) => {
    let done = false;
    const on = () => { if (done) return; done = true; clearTimeout(timer); host.bus.removeEventListener('opened', on); resolve(true); };
    const timer = setTimeout(() => { if (done) return; done = true; host.bus.removeEventListener('opened', on); resolve(false); }, ms);
    host.bus.addEventListener('opened', on);
  });

  function countdown(label, onDone) {
    let left = COUNTDOWN;
    let done = false;
    let timer = 0;
    const stop = () => { done = true; clearInterval(timer); };
    const paint = () => {
      if (done) return;
      if (left <= 0) { stop(); onDone(); return; }
      toast(`${label} in ${left} s`, { action: 'Cancel', onAction: () => { stop(); toast('Stayed here'); }, ms: (left + 1) * 1000 });
      left -= 1;
    };
    paint();
    timer = setInterval(paint, 1000);
  }

  async function playNext(docId) {
    try {
      host.store.go(docId);
      const opened = await waitOpened();
      if (!opened) { toast('That item took too long to open.'); return; }
      setTimeout(() => {
        try { host.player.resume(); } catch { /* the reader still offers play */ }
        setTimeout(() => {
          if (host.player.state === 'paused') toast('Tap play to start the next item');
        }, 900);
      }, 120);
    } catch (e) {
      toast(e.message || 'Could not start the next item.');
    }
  }

  host.player.addEventListener('stopped', (e) => {
    if (e && e.detail && e.detail.reason === 'sleep') sleepAt = Date.now();
  });

  host.player.addEventListener('finished', async () => {
    if (Date.now() - sleepAt < 3000) return;                 // the sleep timer ended this
    const sleep = document.querySelector('.js-sleep');
    if (sleep && sleep.getAttribute('aria-pressed') === 'true' && sleep.dataset.mode === 'chapter') return; // end-of-chapter timer stops here
    let q;
    try { q = await api.get('/api/queue'); } catch { return; }
    if (!q.autoplay) return;
    if (q.count) {
      const head = q.items[0];
      const at = host.player.docId;
      countdown(`Playing ${head.title || 'the next item'}`, async () => {
        if (host.player.docId !== at) return;   // the listener moved on during the countdown
        let d;
        try { d = await api.post('/api/queue/advance'); } catch (e) { toast(e.message); return; }
        if (!d.item) return;
        playNext(d.item.doc);
      });
      return;
    }
    const docId = host.player.docId;
    if (!docId) return;
    let part;
    try { part = await api.get(`/api/queue/next-part/${encodeURIComponent(docId)}`); } catch { return; }
    if (!part || !part.next) return;
    const at = docId;
    countdown(`Continuing with ${part.next.title}`, () => {
      if (host.player.docId !== at) return;
      playNext(part.next.id);
    });
  });
}
