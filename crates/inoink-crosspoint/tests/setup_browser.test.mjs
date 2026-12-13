import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import test from 'node:test';
import { runInNewContext } from 'node:vm';

const source = readFileSync(new URL('../src/setup.rs', import.meta.url), 'utf8');
const script = source.match(/const JS: &str = r#"(.*?)"#;/s)?.[1];
assert.ok(script, 'setup browser script');

const query = 'state=fixture_127.0.0.1_8788&code=fixture%2Bcode';
const callback = `https://justmytwospence.github.io/InoInk/callback.html?${query}`;

function callbackTab(capability, response) {
  const actions = [];
  const events = new Map();
  const element = () => ({
    hidden: true,
    value: '',
    addEventListener(event, fn) { this[event] = fn; },
    select() { actions.push('select'); },
  });
  const ids = ['status', 'retry', 'next', 'recovery', 'recovery-field', 'recovery-address', 'show-callback'];
  const elements = Object.fromEntries(ids.map(id => [id, element()]));
  const location = { pathname: '/callback', search: `?${query}` };
  const page = runInNewContext(script, {
    location,
    history: { replaceState(_, __, path) {
      actions.push(['strip', path]);
      location.search = '';
    } },
    document: { getElementById: id => elements[id] },
    window: { addEventListener: (name, fn) => events.set(name, fn) },
    sessionStorage: {
      getItem(key) {
        assert.equal(key, 'inoink.setup.capability');
        if (capability instanceof Error) throw capability;
        return capability;
      },
      removeItem(key) { actions.push(['remove', key]); },
      setItem() { assert.fail('callback must not persist the OAuth reply'); },
    },
    fetch: async (path, options) => {
      actions.push(['request', path, options.headers.Authorization, options.body]);
      assert.equal(location.search, '');
      assert.ok(response, 'unexpected network request');
      return { status: response.status, json: async () => response.body };
    },
  });
  return { page, actions, elements, events, location };
}

for (const action of ['confirm', 'reauthorize']) {
  for (const savedCapability of [null, 'resumed-session']) {
    test(`setup displays exact ${action} command (${savedCapability ? 'resumed' : 'new'} tab)`, async () => {
      const messages = [];
      const elements = Object.fromEntries(['status', 'app', 'fallback'].map(id => [id, {
        hidden: true,
        addEventListener() {},
      }]));
      Object.defineProperty(elements.status, 'textContent', { set(value) { messages.push(value); } });
      const command = `${action} 012345abcd`;
      let pendingReads = 0;
      await runInNewContext(script, {
        location: { pathname: '/setup', search: '' },
        document: { getElementById: id => elements[id] },
        window: { addEventListener() {} },
        sessionStorage: { getItem: () => savedCapability, setItem() {}, removeItem() {} },
        setTimeout(resolve) { resolve(); },
        fetch: async path => {
          if (path === '/setup/session') {
            return { status: 201, json: async () => ({ capability: 'new-session',
              confirmation: '012345abcd', approval_command: command }) };
          }
          assert.equal(path, '/setup/status');
          return { status: 200, json: async () => ++pendingReads < 3
            ? { status: 'pending', confirmation: '012345abcd', approval_command: command }
            : { status: 'approved' } };
        },
      });
      assert.ok(messages.includes(`Type exactly this in the setup terminal, then press Enter: ${command}`));
      assert.match(messages.at(-1), /This tab is approved/);
      assert.equal(elements.app.hidden, false);
    });
  }
}

for (const capability of [null, new Error('storage disabled'), 'capability-from-another-run']) {
  test(`wrong callback tab retains a manual handoff (${capability ?? 'no capability'})`, async () => {
    const response = { status: 401, body: { error: 'Use the original setup tab.' } };
    const tab = callbackTab(capability, response);
    await tab.page;
    assert.deepEqual(tab.actions[0], ['strip', '/callback']);
    assert.equal(tab.location.search, '');
    const requests = tab.actions.filter(action => action[0] === 'request');
    assert.equal(requests.length, typeof capability === 'string' ? 1 : 0);
    assert.equal(tab.elements.recovery.hidden, false);
    assert.equal(tab.elements['recovery-field'].hidden, true);
    assert.equal(tab.elements['recovery-address'].value, '');
    tab.elements['show-callback'].click();
    assert.equal(tab.elements['recovery-field'].hidden, false);
    assert.equal(tab.elements['recovery-address'].value, callback);
    assert.equal(tab.actions.at(-1), 'select');
    tab.events.get('pagehide')();
    assert.equal(tab.elements['recovery-address'].value, '');
    assert.equal(tab.elements['recovery-field'].hidden, true);
  });
}

test('the approved callback tab submits only after removing the answer from history', async () => {
  const tab = callbackTab('approved-capability', { status: 200, body: { name: '<User>' } });
  await tab.page;
  assert.deepEqual(tab.actions, [
    ['strip', '/callback'],
    ['request', '/setup/finish', 'Bearer approved-capability', JSON.stringify({ query })],
    ['remove', 'inoink.setup.capability'],
  ]);
  assert.equal(tab.elements.status.textContent, 'Signed in as <User>. You can close this page.');
  assert.equal(tab.elements.recovery.hidden, true);
});

test('a published but unsynced grant displays a warning rather than offering another exchange', async () => {
  const warning = 'Credentials were published, but storage did not confirm they will survive a restart.';
  const tab = callbackTab('approved-capability', { status: 200, body: { name: 'User', warning } });
  await tab.page;
  assert.equal(tab.elements.status.textContent, `Signed in as User. ${warning}`);
  assert.equal(tab.elements.next.hidden, false);
  assert.equal(tab.elements.retry.hidden, true);
  assert.equal(tab.elements.recovery.hidden, true);
});
