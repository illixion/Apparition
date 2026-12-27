import { test } from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { describeStore, storeSetting } from '../ui/store-setting.js';

const catalog = JSON.parse(readFileSync(new URL('../ui/strings.json', import.meta.url), 'utf8'));
const running = { running: true, run: 'login', atLogin: true, loginItem: 'on', waiting: null, note: null };

test('every state has a text in every language', () => {
  const states = [running, { ...running, running: false }, { ...running, run: 'child', loginItem: 'needsApproval' }, { ...running, run: 'terminal' }, { ...running, run: null },
    { ...running, waiting: { why: 'update', busy: 2 } }, { ...running, waiting: { why: 'switch', busy: 1 } },
    ...['mac', 'linux', 'none'].map(loginReason => ({ ...running, run: 'child', loginItem: 'unavailable', loginReason }))];
  for (const status of states) {
    const { state, note } = describeStore(status);
    for (const key of [state, note?.key].filter(Boolean)) {
      assert.deepEqual(Object.keys(catalog[key]?.translations ?? {}).sort(), ['de', 'ja', 'ru'], key);
      for (const text of [catalog[key].en, ...Object.values(catalog[key].translations).map(l => l.value)])
        assert.equal(text.includes('{count}'), note?.key === key && 'count' in (note.values ?? {}), text);
    }
  }
});

function page(status) {
  const parts = {}, calls = [];
  const find = role => parts[role] ??= { listeners: {}, addEventListener(name, run) { this.listeners[name] = run; } };
  const invoke = async (command, args) => { calls.push([command, args]); return command === 'host_status' ? status.now : null; };
  const setStatus = (element, text, kind = '') => Object.assign(element, { text, kind });
  const refresh = storeSetting({ find, invoke, setStatus, t: (key, values) => values ? `${key} ${values.count}` : key, messageOf: String });
  return { parts, calls, refresh };
}

test('builds are lost only on a second click', async () => {
  const status = { now: { ...running, waiting: { why: 'switch', busy: 3 }, atLogin: false } };
  const { parts, calls, refresh } = page(status);
  await refresh();
  assert.equal(parts['store-login'].checked, false);
  assert.equal(parts['store-note'].text, 'store_waiting_switch 3');
  await parts['store-replace'].listeners.click();
  assert.equal(parts['store-note'].text, 'store_stop_confirm 3');
  assert.ok(!calls.some(([c]) => c === 'host_replace_now'));
  await parts['store-replace'].listeners.click();
  assert.ok(calls.some(([c]) => c === 'host_replace_now'));
});

test('where the system can not keep it, the box is off and says what it needs', async () => {
  const { parts, refresh } = page({ now: { ...running, run: 'child', loginItem: 'unavailable', loginReason: 'none' } });
  await refresh();
  assert.deepEqual([parts['store-login'].checked, parts['store-login'].disabled], [false, true]);
  assert.equal(parts['store-note'].text, 'store_login_not_here');
});
