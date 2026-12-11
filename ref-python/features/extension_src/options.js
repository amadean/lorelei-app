// Options: where the Lorelei server lives, and a way to prove the address answers.
'use strict';

const DEFAULTS = { server: '__LORELEI_SERVER__' };
const $ = (id) => document.getElementById(id);

const storeGet = (defaults) => new Promise((res) => chrome.storage.sync.get(defaults, (v) => res(v || defaults)));
const storeSet = (values) => new Promise((res) => chrome.storage.sync.set(values, () => res(true)));

function setStatus(text, kind) {
  const el = $('status');
  el.textContent = text || '';
  el.dataset.kind = kind || '';
  el.hidden = !text;
}

function normalise(raw) {
  const value = String(raw || '').trim().replace(/\/+$/, '');
  if (!value) throw new Error('Enter the address of your Lorelei server.');
  let url;
  try { url = new URL(value); } catch (e) { throw new Error('That is not a full address. It should start with https://'); }
  if (!/^https?:$/.test(url.protocol)) throw new Error('Use an http or https address.');
  return url.origin;
}

async function save() {
  let origin;
  try { origin = normalise($('server').value); } catch (e) { setStatus(e.message, 'err'); return; }
  $('server').value = origin;
  try {
    const granted = await chrome.permissions.request({ origins: [origin + '/*'] });
    if (!granted) {
      setStatus('Chrome did not allow access to ' + origin + '. Save again and accept the prompt.', 'err');
      return;
    }
  } catch (e) {
    setStatus('Chrome would not ask for access to that address.', 'err');
    return;
  }
  await storeSet({ server: origin });
  setStatus('Saved. New imports go to ' + origin + '.', 'ok');
}

async function test() {
  let origin;
  try { origin = normalise($('server').value); } catch (e) { setStatus(e.message, 'err'); return; }
  setStatus('Asking ' + origin + ' ...', 'busy');
  let r;
  try {
    r = await fetch(origin + '/api/health', { cache: 'no-store' });
  } catch (e) {
    setStatus('No answer from ' + origin + '. Check the address, the port and that the server is running.', 'err');
    return;
  }
  if (!r.ok) {
    setStatus(origin + ' answered HTTP ' + r.status + '. If Lorelei asks for a password, sign in there first.', 'err');
    return;
  }
  const d = await r.json().catch(() => ({}));
  setStatus('Lorelei ' + (d.version || '') + ' answered. Voices ready: ' + (d.fish ? 'yes' : 'no'), 'ok');
}

async function init() {
  const got = await storeGet(DEFAULTS);
  $('server').value = String(got.server || DEFAULTS.server);
  $('save').addEventListener('click', save);
  $('test').addEventListener('click', test);
  $('server').addEventListener('keydown', (e) => { if (e.key === 'Enter') save(); });
}

document.addEventListener('DOMContentLoaded', init);
