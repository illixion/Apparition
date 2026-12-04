import { test } from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';

// l10n.js replaces a localized element's children with the catalog text, keeping only the child elements the text
// names as `{slot}`. A label like `Device<select>` whose catalog entry has no `{select}` loses its select, in every
// language (the Troubleshooting buttons went dead that way: the page's script looks for the select and stops).
test('every element a localized one contains is kept by its catalog text', () => {
  const html = readFileSync(new URL('../ui/index.html', import.meta.url), 'utf8');
  const catalog = JSON.parse(readFileSync(new URL('../ui/strings.json', import.meta.url), 'utf8'));
  const voids = new Set(['input', 'br', 'img', 'hr', 'meta', 'link']);
  const stack = [];
  const problems = [];
  for (const match of html.matchAll(/<(\/?)([a-zA-Z][a-zA-Z0-9-]*)((?:[^>"']|"[^"]*"|'[^']*')*?)(\/?)>/g)) {
    const [, closing, name, attributes, selfClosing] = match;
    if (closing) {
      while (stack.length && stack.pop().name !== name.toLowerCase());
      continue;
    }
    const parent = stack.at(-1);
    if (parent?.key) {
      const slot = /data-l10n-slot="([^"]+)"/.exec(attributes)?.[1];
      const entry = catalog[parent.key];
      if (!slot) problems.push(`<${name}> inside ${parent.key} has no data-l10n-slot`);
      else if (entry) {
        for (const text of [entry.en, ...Object.values(entry.translations ?? {}).map(t => t.value)]) {
          if (!text.includes(`{${slot}}`)) problems.push(`${parent.key}: "${text.slice(0, 40)}" lacks {${slot}}`);
        }
      }
    }
    if (!selfClosing && !voids.has(name.toLowerCase()) && !/^(script|style)$/i.test(name)) {
      stack.push({ name: name.toLowerCase(), key: /data-l10n="([^"]+)"/.exec(attributes)?.[1] });
    }
  }
  assert.deepEqual(problems, []);
});
