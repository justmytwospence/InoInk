import test from 'node:test';
import assert from 'node:assert/strict';
import { readFile } from 'node:fs/promises';
import vm from 'node:vm';

const dir = new URL('./', import.meta.url);
const source = await readFile(new URL('plugin.js', dir), 'utf8');
const manifest = JSON.parse(await readFile(new URL('manifest.json', dir), 'utf8'));

function card(open = () => {}) {
  const status = { textContent: '' };
  const button = {};
  const container = {
    innerHTML: '',
    querySelector(selector) {
      if (selector === '#inoink-status') return status;
      if (selector === '#inoink-sign-in') return button;
      throw new Error(`Unexpected selector: ${selector}`);
    },
  };
  let registrations = 0;
  const forbidden = () => { throw new Error('Unexpected reader API call'); };
  const api = new Proxy({}, { get: forbidden });
  vm.runInNewContext(source, {
    CrossPoint: { registerPlugin(fn) { registrations++; fn(container, api); } },
    window: { open },
    fetch: forbidden,
    localStorage: new Proxy({}, { get: forbidden }),
    sessionStorage: new Proxy({}, { get: forbidden }),
  });
  assert.equal(registrations, 1);
  return { container, status, button };
}

test('registers setup card synchronously without credential fields', () => {
  const { container } = card();
  assert.match(container.innerHTML, /Sign in with Inoreader/);
  assert.match(container.innerHTML, /inoink-crosspoint setup --data DIR/);
  assert.match(container.innerHTML, /same computer/);
  assert.match(container.innerHTML, /Confirm the code/);
  assert.doesNotMatch(container.innerHTML, /<input|<form/i);
});

test('opens only the fixed local setup page without an opener or referrer', () => {
  let args;
  const { button, status } = card((...values) => { args = values; });
  button.onclick();
  assert.deepEqual(args, ['http://127.0.0.1:8788/setup', '_blank', 'noopener,noreferrer']);
  assert.match(status.textContent, /pop-ups/);
});

test('reports failures without injecting exception text as HTML', () => {
  const { button, status, container } = card(() => { throw new Error('<img src=x onerror=alert(1)>'); });
  const html = container.innerHTML;
  button.onclick();
  assert.match(status.textContent, /Could not open setup/);
  assert.doesNotMatch(status.textContent, /<img/);
  assert.equal(container.innerHTML, html);
});

test('manifest lists only static public payload and required capability', async () => {
  assert.equal(manifest.name, 'inoink');
  assert.equal(manifest.mount, 'settings');
  assert.deepEqual(manifest.requires, ['catalog.list_index_mapping']);
  assert.deepEqual(manifest.files, ['manifest.json', 'device.json', 'plugin.js', 'README.md', 'LICENSE']);
  for (const file of manifest.files) {
    assert.doesNotMatch(file, /config|token|credential/i);
    assert.ok((await readFile(new URL(file, dir))).length > 0);
  }
});
