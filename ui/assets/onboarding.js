// First run: the only setup Lorelei needs is a Fish Audio key.
//
// A calm full-screen card in the app's own shell (the same paper, ink and Gambetta
// headline as the library), a password field with a Paste button, and a Start that really
// tests the key before it is stored. Light and dark come from app.css's variables.
import { h } from './util.js';

const bridge = window.LoreleiBridge;
let sheet = null;

function styles() {
  if (document.getElementById('obCss')) return;
  document.head.append(h('link', { rel: 'stylesheet', id: 'obCss', href: new URL('./onboarding.css', import.meta.url).href }));
}

const MESSAGES = {
  ok: 'That works. Setting up your library…',
  wrong_key: 'Fish did not accept that code. Copy it again from the Fish page and paste it here.',
  no_free: 'Fish’s free voices are not answering right now. Try again in a few minutes.',
  network: 'Lorelei cannot reach the internet. Check your connection and try again.',
  empty: 'Paste the code from step 2 first.',
};

const KEYS_PAGE = 'https://fish.audio/app/api-keys/';

function card({ replacing }) {
  const status = h('p', { class: 'ob__status small', id: 'obStatus', role: 'status', 'aria-live': 'polite' });
  const input = h('input', {
    class: 'well ob__input', id: 'obKey', type: 'password', placeholder: 'Paste the code here',
    autocomplete: 'off', spellcheck: 'false', 'aria-label': 'Your Fish Audio code',
  });
  const go = h('button', { class: 'key key--ink key--wide ob__go', id: 'obGo', type: 'button' }, 'Start listening');
  const paste = h('button', { class: 'key ob__paste', id: 'obPaste', type: 'button' }, 'Paste');
  const open = h('button', { class: 'key key--wide ob__open', id: 'obHelp', type: 'button' }, 'Open Fish Audio');
  const close = replacing
    ? h('button', { class: 'key key--icon ob__close', type: 'button', 'aria-label': 'Close' }, '×')
    : null;
  const step = (n, title, body, ...extra) => h('li', { class: 'ob__step' },
    h('span', { class: 'ob__num', 'aria-hidden': 'true', text: String(n) }),
    h('div', { class: 'ob__stepbody' }, h('p', { class: 'ob__stept', text: title }),
      body ? h('p', { class: 'small muted', text: body }) : null, ...extra));

  const root = h('div', { class: 'ob', id: 'onboarding', role: 'dialog', 'aria-modal': 'true', 'aria-labelledby': 'obH' },
    h('div', { class: 'ob__card' },
      close,
      h('p', { class: 'ob__mark', text: 'Lorelei' }),
      h('h1', { class: 'ob__h', id: 'obH', text: replacing ? 'Change your Fish Audio code' : 'Lorelei reads your books aloud.' }),
      h('p', { class: 'ob__lead', text: 'The voices come from Fish Audio. It’s free: you only need your own code from them, once.' }),
      h('ol', { class: 'ob__steps' },
        step(1, 'Make a free Fish Audio account', 'Sign up with your email or Google. No card needed.', open),
        step(2, 'Copy your code', 'On the Fish page, press “Get your API key” and copy the code it shows.'),
        step(3, 'Paste it here', '', h('div', { class: 'ob__field' }, input, paste))),
      go,
      status,
      h('p', { class: 'small muted ob__privacy', text: 'Your code stays on this device. Lorelei only uses Fish’s free voices, so it never costs you anything.' })));

  const setStatus = (text, kind = '') => {
    status.textContent = text || '';
    status.dataset.kind = kind;
    status.classList.toggle('is-busy', kind === 'busy');
  };

  paste.addEventListener('click', async () => {
    try {
      const text = await navigator.clipboard.readText();
      if (text) { input.value = text.trim(); setStatus(''); input.focus(); }
    } catch {
      setStatus('Your browser did not let us read the clipboard. Paste with the keyboard.', 'err');
      input.focus();
    }
  });

  open.addEventListener('click', () => {
    bridge.openExternal(KEYS_PAGE).catch(() => {
      setStatus('Open fish.audio/app/api-keys in your web browser.', 'err');
    });
  });

  const submit = async () => {
    const key = input.value.trim();
    if (!key) { setStatus(MESSAGES.empty, 'err'); input.focus(); return; }
    go.disabled = true; paste.disabled = true;
    setStatus('Checking your key…', 'busy');
    let result;
    try {
      result = await bridge.invoke('set_fish_key', { key });
    } catch (e) {
      go.disabled = false; paste.disabled = false;
      setStatus(String(e || 'Something went wrong.'), 'err');
      return;
    }
    if (!result || !result.ok) {
      go.disabled = false; paste.disabled = false;
      setStatus(MESSAGES[result && result.status] || (result && result.message) || 'That key did not work.', 'err');
      input.select();
      return;
    }
    setStatus(MESSAGES.ok, 'ok');
    sheet.resolve(true);
    setTimeout(() => { if (sheet) sheet.close(); }, replacing ? 700 : 900);
  };

  go.addEventListener('click', submit);
  input.addEventListener('keydown', (e) => { if (e.key === 'Enter') submit(); });
  if (close) close.addEventListener('click', () => sheet.close());

  return root;
}

/**
 * Show the card. Resolves `true` once a key is stored. With `replacing: true` it is a
 * sheet over Settings (change/remove) instead of the blocking first run.
 */
export function showOnboarding({ replacing = false } = {}) {
  styles();
  if (sheet) return sheet.promise;
  const root = card({ replacing });
  document.body.append(root);
  document.body.classList.add('ob-open');
  const input = root.querySelector('#obKey');
  setTimeout(() => input.focus(), 60);

  let resolve;
  const promise = new Promise((r) => { resolve = r; });
  sheet = {
    el: root,
    promise,
    resolve,
    close() {
      root.remove();
      document.body.classList.remove('ob-open');
      sheet = null;
      resolve(false);
    },
  };
  return promise;
}
