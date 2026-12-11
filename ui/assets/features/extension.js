// Browser extension: the install page and the bookmarklet entry point.
//
//   #/x/extension                      install instructions, bookmarklet, download, recents
//   #/x/extension/add?url=...&title=..  imports that page and opens the reader
//
// The bookmarklet encodes the page URL and title twice: the app router decodes the fragment once and
// readQuery decodes the values once more, so & and # inside a URL survive the trip.
export default function init(host) {
  host.add('views', {
    id: 'extension',
    title: 'Browser extension',
    render: (box, params) => route(box, params, host),
  });

  host.add('settingsSections', {
    id: 'extension',
    order: 120,
    render: (box) => settingsBlock(box, host),
  });
}

// ---------------------------------------------------------------- bookmarklet code

function bookmarklet(origin) {
  const base = String(origin || location.origin).replace(/\/+$/, '');
  return "javascript:(function(){var u=location.href,t=document.title||'';"
    + `window.open('${base}/#/x/extension/add?url='+encodeURIComponent(encodeURIComponent(u))`
    + "+'&title='+encodeURIComponent(encodeURIComponent(t)),'_blank');})()";
}

function ago(seconds) {
  const t = Number(seconds) || 0;
  if (!t) return '';
  const mins = Math.round((Date.now() / 1000 - t) / 60);
  if (mins < 1) return 'just now';
  if (mins < 60) return `${mins} min ago`;
  const hours = Math.round(mins / 60);
  if (hours < 24) return `${hours} h ago`;
  return `${Math.round(hours / 24)} d ago`;
}

function route(box, params, host) {
  const raw = String(params || '');
  const cut = raw.indexOf('?');
  const name = cut < 0 ? raw : raw.slice(0, cut);
  const query = cut < 0 ? '' : raw.slice(cut + 1);
  if (name === 'add') return addPage(box, query, host);
  return installPage(box, host);
}

// Split on & and decode each value once. URLSearchParams would turn a + into a space, and a page
// address can contain a +.
function readQuery(query) {
  const out = {};
  for (const part of String(query || '').split('&')) {
    const cut = part.indexOf('=');
    if (cut < 1) continue;
    const key = part.slice(0, cut);
    const raw = part.slice(cut + 1);
    try { out[decodeURIComponent(key)] = decodeURIComponent(raw); } catch (e) { out[key] = raw; }
  }
  return out;
}

// ---------------------------------------------------------------- the bookmarklet entry point

async function addPage(box, query, host) {
  const { h } = host.ui;
  const q = readQuery(query);
  const url = (q.url || '').trim();
  const title = (q.title || '').trim();

  const spinner = h('span', { class: 'spin' });
  const status = h('p', { class: 'small muted', text: 'Reading the page. This takes a few seconds.' });
  const head = h('h1', { class: 'h2', text: 'Adding to Lorelei' });
  const more = h('div', { class: 'xext__row' });
  box.replaceChildren(h('section', { class: 'xext xext--add' },
    h('div', { class: 'xext__head' },
      head,
      h('p', { class: 'muted xext__url', text: url || 'No page address was passed in.' })),
    h('div', { class: 'xext__state' }, spinner, status),
    more));

  const fail = (text) => {
    spinner.remove();
    head.textContent = 'That page did not arrive';
    status.className = 'import__err small';
    status.textContent = text;
    more.replaceChildren(
      h('a', { class: 'key', href: '#/library' }, h('span', { text: 'Open Lorelei' })),
      h('a', { class: 'key', href: '#/x/extension' }, h('span', { text: 'Bookmarklet' })));
  };

  if (!/^https?:\/\//i.test(url)) {
    fail('A page address is required. Open the bookmarklet on a page, or use Link in Add to library.');
    return;
  }

  // Sending the same page twice should open it, not duplicate it.
  try {
    const lib = await host.api.get('/api/library');
    const hit = ((lib && lib.items) || []).find((d) => d.source === url);
    if (hit) {
      spinner.remove();
      head.textContent = 'Already in your library';
      status.textContent = `${hit.title}. Opening it.`;
      setTimeout(() => host.store.go(hit.id), 400);
      return;
    }
  } catch (e) { /* the import below is the real check */ }

  try {
    const form = new FormData();
    form.append('url', url);
    if (title) form.append('title', title);
    const doc = await host.api.post('/api/import', form);
    spinner.remove();
    head.textContent = 'Added to your library';
    status.textContent = `${doc.title}. Opening the reader.`;
    setTimeout(() => host.store.go(doc.id), 600);
  } catch (e) {
    fail(e.message);
  }
}

// ---------------------------------------------------------------- the install page

function installPage(box, host) {
  const { h, icon, toast } = host.ui;
  const origin = location.origin;
  const code = bookmarklet(origin);

  const size = h('span', { class: 'small muted', text: '' });
  const codeBox = h('textarea', { class: 'well well--area xext__code', rows: 3, readonly: true, spellcheck: 'false', hidden: true });
  const dragLink = h('a', {
    class: 'key key--ink', href: code, draggable: 'true', id: 'extBookmarklet',
    title: 'Drag this link to your bookmarks bar',
  }, icon('bookmark'), h('span', { text: 'Send to Lorelei' }));
  dragLink.addEventListener('click', (e) => {
    e.preventDefault();
    toast('Drag this link to your bookmarks bar, then open it on any page.');
  });

  const copy = h('button', { class: 'key', type: 'button' }, icon('paste'), h('span', { text: 'Copy the code' }));
  copy.addEventListener('click', async () => {
    try {
      await navigator.clipboard.writeText(code);
      toast('Copied. Save it as a bookmark named Send to Lorelei.');
    } catch (e) {
      codeBox.hidden = false;
      codeBox.value = code;
      codeBox.select();
      toast('Copy the code below and save it as a bookmark.');
    }
  });

  const recent = h('ol', { class: 'stack xext__recent' }, h('li', { class: 'small muted', text: 'Loading' }));

  box.replaceChildren(h('section', { class: 'xext' },
    h('div', { class: 'xext__head' },
      h('h1', { class: 'h2', text: 'Send pages to Lorelei' }),
      h('p', { class: 'muted xext__lede', text: 'Add the page you are reading to your library without leaving it. Chrome and Edge get a small extension; every other browser gets a bookmark.' })),

    h('div', { class: 'xext__col' },
      h('h3', { class: 'h3', text: 'Chrome and Edge' }),
      h('p', { class: 'small muted', text: 'Download the folder, unzip it, then open chrome://extensions, switch on Developer mode, choose Load unpacked and pick the unzipped folder. Right-click menus work on pages, links and selections as well as the toolbar button.' }),
      h('div', { class: 'xext__row' },
        h('a', { class: 'key key--ink', href: '/download/lorelei-extension.zip', download: 'lorelei-extension.zip' },
          icon('download'), h('span', { text: 'Download the extension' })),
        size),

      h('h3', { class: 'h3', text: 'Any browser, including phones' }),
      h('p', { class: 'small muted', text: 'Open the bookmark on any page and the page is added and opened here. On a phone, copy the code and make a bookmark whose address is exactly that code.' }),
      h('div', { class: 'xext__drag' },
        h('p', { class: 'small muted xext__grab', text: 'Drag this to your bookmarks bar' }),
        h('div', { class: 'xext__row' }, dragLink, copy),
        codeBox)),

    h('div', { class: 'xext__col' },
      h('h3', { class: 'h3', text: 'Recently added' }),
      h('p', { class: 'small muted', text: 'Pages that arrive from a browser land here first.' }),
      recent,
      h('div', { class: 'xext__where' },
        h('h3', { class: 'h3', text: 'Where it points' }),
        h('p', { class: 'xext__origin', text: origin }),
        h('p', { class: 'small muted', text: 'The download and the bookmarklet are built by this server, so both always match the app you are reading now.' })))));

  host.api.get('/api/extension/info').then((d) => {
    if (!d) return;
    const kb = Math.max(1, Math.round((d.size || 0) / 1024));
    size.textContent = `${(d.files || []).length} files, ${kb} KB`;
    if (typeof d.bookmarklet === 'string' && d.bookmarklet.startsWith('javascript:')) {
      dragLink.href = d.bookmarklet;
      dragLink.dataset.server = d.server || '';
    }
  }).catch(() => { size.textContent = ''; });

  host.api.get('/api/library').then((d) => {
    const items = ((d && d.items) || []).slice().sort((a, b) => (b.created || 0) - (a.created || 0)).slice(0, 5);
    if (!items.length) {
      recent.replaceChildren(h('li', { class: 'small muted', text: 'Nothing yet. Send a page from a browser and it appears here.' }));
      return;
    }
    recent.replaceChildren(...items.map((it) => {
      const row = h('li', {}, h('button', { class: 'opt', type: 'button' },
        icon(it.kind === 'url' ? 'link' : 'book'),
        h('span', {}, it.title || 'Untitled',
          h('span', { class: 'small muted', text: ago(it.created) }))));
      row.querySelector('button').addEventListener('click', () => host.store.go(it.id));
      return row;
    }));
  }).catch((e) => {
    recent.replaceChildren(h('li', { class: 'small muted', text: e.message }));
  });
}

// ---------------------------------------------------------------- settings

function settingsBlock(box, host) {
  const { h, icon } = host.ui;
  box.replaceChildren(
    h('h3', { class: 'h3', text: 'Browser extension' }),
    h('p', { class: 'small muted', text: 'Send the page or the selection you are reading straight to your library, from Chrome, Edge or a bookmark.' }),
    h('a', { class: 'key key--wide', href: '#/x/extension' }, icon('link'), h('span', { text: 'Set up the browser button' })));
}
