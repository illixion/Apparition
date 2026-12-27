import { test } from 'node:test';
import assert from 'node:assert/strict';
import { PROJECT_FIELDS, STORE_FIELDS, changesOf, rowsToSettings, settingRows } from '../ui/settings-form.js';

test('build settings survive the form in every shape config.json allows', () => {
  for (const value of [
    ['A=1', 'B=2'],
    { main: ['A=1'], '*': ['B=2'] },
    { '*': { visionOS: ['A=1'], '*': ['B=2'] } },
  ]) {
    const back = rowsToSettings(settingRows(value));
    assert.deepEqual(settingRows(back), settingRows(value));
  }
  assert.deepEqual(rowsToSettings([{ branch: 'dev', platform: '', lines: ['A=1'] }]), { dev: { '*': ['A=1'] } });
  assert.equal(rowsToSettings(settingRows(undefined)), null);
});

test('only what changed is sent, and an emptied field is sent as null', () => {
  assert.deepEqual(changesOf({ a: 1, b: ['x'], c: 'y', d: null }, { a: 1, b: ['x', 'z'], c: null, d: undefined }), { b: ['x', 'z'], c: null });
});

test('every setting the Store accepts has a field', async () => {
  const { readFileSync } = await import('node:fs');
  const rust = readFileSync(new URL('../../service/src/settings.rs', import.meta.url), 'utf8');
  const keys = name => [...rust.match(new RegExp(`const ${name}: [^=]*= &?\\[([^\\]]*)\\]`))[1].matchAll(/"(\w+)"/g)].map(m => m[1]);
  assert.deepEqual(STORE_FIELDS.map(f => f.key).sort(), keys('STORE').sort());
  assert.deepEqual(PROJECT_FIELDS.map(f => f.key).sort(), keys('PROJECT').sort());
});
