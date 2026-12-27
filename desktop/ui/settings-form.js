// The Store's settings and a project's, in a dialog of their own: the pages around it repaint while
// builds run, and would take half-typed changes with them. Every key of config.json a person may
// change is here (service/src/settings.rs checks them), so nobody has to edit that file.
//
// A field turns its value into controls and back. Only what was changed is sent; an emptied field
// goes back to its default.

/** @typedef {{key: string, title: string, hint?: string, kind: string, [more: string]: any}} Field */

const lines = (/** @type {string} */ text) => text.split('\n').map(l => l.trim()).filter(Boolean);
const same = (/** @type {any} */ a, /** @type {any} */ b) => JSON.stringify(a ?? null) === JSON.stringify(b ?? null);

/** @type {[string, string][]} */
const DEPLOY = [['launch', 'Launch after installing'], ['mcp', 'Debug server for agents'], ['jit', 'JIT'], ['buildDebug', 'Debug configuration'], ['inject', 'Live code changes']];

/** @type {Field[]} */
export const STORE_FIELDS = [
  { key: 'autoUpdate', title: 'Automatic updates', kind: 'group', fields: [
    { key: 'enabled', title: 'Build and install what is behind by itself', kind: 'check' },
    { key: 'settleMinutes', title: 'Minutes without a new commit before it starts', kind: 'number', placeholder: '5' }] },
  { key: 'deployDefaults', title: 'Ticked when you open the install options', kind: 'group', fields: DEPLOY.map(([key, title]) => ({ key, title, kind: 'choice' })) },
  { key: 'bundlePrefix', title: 'Only follow apps whose bundle ID starts with', hint: 'One per line. Empty follows every app on your devices.', kind: 'lines' },
  { key: 'ledgerOnlyDevices', title: 'Devices to leave alone', hint: 'One device name per line. The Store does not ask these for their apps by itself.', kind: 'lines' },
  { key: 'maxConcurrentBuilds', title: 'Builds at once', hint: 'Used from the next start of the Store.', kind: 'number', placeholder: '2' },
  { key: 'cloneMaxAgeDays', title: 'Days to keep an unused build copy', kind: 'number', placeholder: '7' },
  { key: 'altSource', title: 'AltStore source', kind: 'group', fields: [
    { key: 'enabled', title: 'Publish a source for AltStore and SideStore', kind: 'check' },
    { key: 'name', title: 'Name', kind: 'text' }, { key: 'subtitle', title: 'Subtitle', kind: 'text' },
    { key: 'developerName', title: 'Developer name', kind: 'text' }, { key: 'identifier', title: 'Identifier', kind: 'text' },
    { key: 'iconURL', title: 'Icon address', kind: 'text' }, { key: 'website', title: 'Website', kind: 'text' },
    { key: 'branch', title: 'Branch', kind: 'text', placeholder: 'main' },
    { key: 'holdSeconds', title: 'Seconds a download waits for its build', kind: 'number', placeholder: '50' },
    { key: 'linkTtlDays', title: 'Days a download link works', kind: 'number', placeholder: '7' }] },
  { key: 'port', title: 'Port', hint: 'Used from the next start of the Store. Links and apps made for the old port stop reaching it.', kind: 'number', placeholder: '8484' },
  { key: 'buildManifestDir', title: 'Folder for kept builds', hint: 'An existing folder. Builds already kept are not moved.', kind: 'text', placeholder: '~/.local/state/apparition/builds' },
  { key: 'apparitionCli', title: 'Command line used for builds', hint: 'Empty uses the one inside Apparition.', kind: 'text' },
  { key: 'debugtraceTool', title: 'DebugTrace agent tool', kind: 'text' },
  { key: 'debugtraceInjectTool', title: 'DebugTrace live code tool', kind: 'text' },
];

/** @type {Field[]} */
export const PROJECT_FIELDS = [
  { key: 'path', title: 'Folder', hint: 'The Git checkout on the Mac. Change it after moving the project.', kind: 'text' },
  { key: 'platforms', title: 'Installs on', kind: 'rows', add: 'Add device', columns: [['platform', 'Platform', 'visionOS'], ['device', 'Device', 'Vision Pro'], ['bundleId', 'Bundle ID', 'com.example.app']] },
  { key: 'macApps', title: 'Mac apps', hint: 'Platform is the name build-signing.conf knows the app by, if there are several.', kind: 'rows', add: 'Add Mac app',
    columns: [['name', 'Name', 'My App for Mac'], ['bundleId', 'Bundle ID', 'com.example.app.mac'], ['platform', 'Platform (optional)', 'macOS'], ['branch', 'Branch (optional)', 'main']] },
  { key: 'branches', title: 'Branches to offer', hint: 'One local branch per line. The first is the one devices follow, unless set below.', kind: 'lines' },
  { key: 'deviceBranches', title: 'Devices that follow another branch', kind: 'pairs', add: 'Add device', columns: [['device', 'Device', 'Vision Pro'], ['branch', 'Branch', 'dev']] },
  { key: 'deployDefaults', title: 'Ticked when you open the install options', kind: 'group', fields: DEPLOY.map(([key, title]) => ({ key, title, kind: 'choice' })) },
  { key: 'buildSettings', title: 'Extra build settings', hint: 'KEY=VALUE, one per line. A row for a named branch replaces the rows for every branch, and one for a named platform those for every platform.', kind: 'settings', add: 'Add build settings' },
  { key: 'cloneExclude', title: 'Folders to leave out of build copies', hint: 'One per line, such as target or clients/android. Only folders a build does not need.', kind: 'lines' },
  { key: 'altSource', title: 'AltStore source', kind: 'altsource', fields: [
    { key: 'branch', title: 'Branch', kind: 'text' }, { key: 'platforms', title: 'Only these platforms, one per line', kind: 'lines' },
    { key: 'subtitle', title: 'Subtitle', kind: 'text' }, { key: 'description', title: 'Description', kind: 'text' },
    { key: 'developerName', title: 'Developer name', kind: 'text' }, { key: 'category', title: 'Category', kind: 'text' }, { key: 'iconURL', title: 'Icon address', kind: 'text' }] },
];

/** `buildSettings` as rows of one branch, one platform ('' is every one) and their lines.
 * @param {any} value @returns {{branch: string, platform: string, lines: string[]}[]} */
export function settingRows(value) {
  const name = (/** @type {string} */ key) => key === '*' ? '' : key;
  if (!value) return [];
  if (Array.isArray(value)) return [{ branch: '', platform: '', lines: value }];
  return Object.entries(value).flatMap(([branch, inner]) => Array.isArray(inner) ? [{ branch: name(branch), platform: '', lines: inner }]
    : Object.entries(inner).map(([platform, list]) => ({ branch: name(branch), platform: name(platform), lines: /** @type {string[]} */ (list) })));
}

/** The rows as `buildSettings`; null when there are none.
 * @param {{branch: string, platform: string, lines: string[]}[]} rows */
export function rowsToSettings(rows) {
  if (!rows.length) return null;
  if (rows.every(r => !r.branch && !r.platform)) return rows.flatMap(r => r.lines);
  /** @type {Record<string, any>} */
  const out = {};
  for (const { branch, platform, lines: list } of rows) {
    const inner = out[branch || '*'] ??= {};
    inner[platform || '*'] = [...inner[platform || '*'] ?? [], ...list];
  }
  return out;
}

/** What to send: the keys that differ, null for one that was emptied.
 * @param {Record<string, any>} before @param {Record<string, any>} after */
export function changesOf(before, after) {
  return Object.fromEntries(Object.keys(after).filter(k => !same(before[k], after[k])).map(k => [k, after[k] ?? null]));
}

const make = (/** @type {string} */ tag, className = '', text = '') => Object.assign(document.createElement(tag), { className, textContent: text });
const press = (/** @type {string} */ text, /** @type {() => void} */ action, className = 'button quiet small') => {
  const node = /** @type {HTMLButtonElement} */ (make('button', className, text));
  node.type = 'button';
  node.addEventListener('click', action);
  return node;
};

/** Draws one field. Returns its node and what reads it back (null for nothing set).
 * @param {Field} field @param {any} value @returns {{node: HTMLElement, read: () => any}} */
function draw(field, value) {
  const label = (/** @type {HTMLElement} */ control) => {
    const node = make('label', 'settings-line', field.title);
    if (field.hint) { control.title = field.hint; node.append(make('span', 'hint', field.hint)); }
    node.append(control);
    return node;
  };
  const group = (/** @type {HTMLElement[]} */ ...inside) => {
    const node = make('fieldset', 'settings-group');
    node.append(make('legend', '', field.title));
    if (field.hint) node.append(make('p', 'hint', field.hint));
    node.append(...inside);
    return node;
  };
  const input = (/** @type {string} */ type, /** @type {any} */ now, placeholder = '') => {
    const node = /** @type {HTMLInputElement} */ (make('input'));
    node.type = type; node.placeholder = placeholder;
    node.value = now ?? '';
    return node;
  };
  const inner = (/** @type {any} */ from) => {
    const parts = /** @type {Field[]} */ (field.fields).map(f => ({ key: f.key, before: from?.[f.key], ...draw(f, from?.[f.key]) }));
    // An emptied one is sent as null, so that it is taken out; one never set isn't mentioned.
    const read = () => {
      const out = Object.fromEntries(parts.map(p => [p.key, p.read()]).filter(([key, v]) => v != null || from?.[key] != null));
      return Object.keys(out).length ? out : null;
    };
    return { nodes: parts.map(p => p.node), read };
  };
  switch (field.kind) {
    case 'check': {
      const box = input('checkbox', ''); box.checked = value === true;
      const node = make('label', 'check'); node.append(box, make('span', '', field.title));
      return { node, read: () => box.checked || value != null ? box.checked : null };
    }
    case 'choice': {
      const pick = /** @type {HTMLSelectElement} */ (make('select'));
      for (const [key, text] of [['', 'Default'], ['true', 'On'], ['false', 'Off']]) pick.append(Object.assign(make('option', '', text), { value: key }));
      pick.value = value == null ? '' : String(value);
      return { node: label(pick), read: () => pick.value === '' ? null : pick.value === 'true' };
    }
    case 'number': {
      const box = input('number', value, field.placeholder);
      return { node: label(box), read: () => box.value.trim() === '' ? null : Number(box.value) };
    }
    case 'lines': {
      const box = /** @type {HTMLTextAreaElement} */ (make('textarea'));
      box.rows = 2; box.value = [value ?? []].flat().join('\n');
      return { node: label(box), read: () => { const all = lines(box.value); return all.length ? all : null; } };
    }
    case 'group': {
      const { nodes, read } = inner(value);
      return { node: group(...nodes), read };
    }
    case 'altsource': {
      const on = input('checkbox', ''); on.checked = value !== false;
      const row = make('label', 'check'); row.append(on, make('span', '', 'List this project in the AltStore source'));
      const { nodes, read } = inner(value === true ? null : value);
      return { node: group(row, ...nodes), read: () => on.checked ? read() ?? (value === true ? true : null) : false };
    }
    case 'rows': case 'pairs': case 'settings': {
      /** @type {{read: () => any}[]} */
      const rows = [];
      const list = make('div', 'settings-rows');
      const columns = field.kind === 'settings' ? [['branch', 'Branch', 'every branch'], ['platform', 'Platform', 'every platform']] : field.columns;
      const add = (/** @type {any} */ now = {}) => {
        const row = make('div', 'settings-row');
        const cells = columns.map((/** @type {string[]} */ [key, title, placeholder]) => {
          const box = input('text', now[key], placeholder); box.setAttribute('aria-label', title); row.append(box);
          return [key, box];
        });
        const text = /** @type {HTMLTextAreaElement} */ (make('textarea'));
        if (field.kind === 'settings') { text.rows = 2; text.value = (now.lines ?? []).join('\n'); text.placeholder = 'KEY=VALUE'; text.setAttribute('aria-label', 'Build settings'); row.append(text); }
        const entry = { read: () => {
          const out = Object.fromEntries(cells.map((/** @type {[string, HTMLInputElement]} */ [key, box]) => [key, box.value.trim()]));
          return field.kind === 'settings' ? { ...out, lines: lines(text.value) } : out;
        } };
        rows.push(entry);
        row.append(press('Remove', () => { rows.splice(rows.indexOf(entry), 1); row.remove(); }));
        list.append(row);
      };
      const start = field.kind === 'settings' ? settingRows(value) : field.kind === 'pairs' ? Object.entries(value ?? {}).map(([device, branch]) => ({ device, branch })) : value ?? [];
      start.forEach(add);
      return { node: group(list, press(field.add, () => add())), read: () => {
        const all = rows.map(r => r.read());
        if (field.kind === 'settings') return rowsToSettings(all);
        // A row left empty is no row; one half filled goes to the Store, which says what is missing.
        const filled = all.filter(r => Object.values(r).some(Boolean));
        if (field.kind === 'pairs') return filled.length ? Object.fromEntries(filled.map(r => [r.device, r.branch])) : null;
        const kept = filled.map(r => Object.fromEntries(Object.entries(r).filter(([, v]) => v)));
        return kept.length || field.key === 'platforms' ? kept : null;
      } };
    }
    default: {
      const box = input('text', value, field.placeholder);
      return { node: label(box), read: () => box.value.trim() || null };
    }
  }
}

/** Opens the dialog. `save(changes)` rejects with what is wrong, which is shown; the dialog then stays.
 * @param {{title: string, note?: string, fields: Field[], values: Record<string, any>, save: (changes: any) => Promise<any>, extra?: HTMLElement[]}} what */
export function openSettings({ title, note, fields, values, save, extra = [] }) {
  const dialog = /** @type {HTMLDialogElement} */ (make('dialog', 'prompt settings-dialog'));
  dialog.setAttribute('aria-label', title);
  const form = /** @type {HTMLFormElement} */ (make('form'));
  const parts = fields.map(f => ({ key: f.key, ...draw(f, values[f.key]) }));
  const now = () => Object.fromEntries(parts.map(p => [p.key, p.read()]));
  const before = now();
  const problem = make('p', 'status error'); problem.setAttribute('role', 'alert');
  const done = /** @type {HTMLButtonElement} */ (make('button', 'button primary', 'Save')); done.type = 'submit';
  const body = make('div', 'settings-body'); body.append(...parts.map(p => p.node));
  const foot = make('div', 'service-row'); foot.append(done, press('Cancel', () => dialog.close(), 'button quiet'), ...extra);
  form.noValidate = true;
  form.append(make('h2', 'small', title), ...(note ? [make('p', 'hint', note)] : []), body, problem, foot);
  form.addEventListener('submit', async event => {
    event.preventDefault();
    const changes = changesOf(before, now());
    if (!Object.keys(changes).length) { dialog.close(); return; }
    done.disabled = true; problem.textContent = '';
    try { await save(changes); dialog.close(); }
    catch (error) { problem.textContent = String(/** @type {any} */ (error)?.message || error); }
    finally { done.disabled = false; }
  });
  dialog.addEventListener('close', () => dialog.remove());
  dialog.append(form);
  document.body.append(dialog);
  dialog.showModal();
  body.querySelector('input')?.focus({ preventScroll: true });
  return dialog;
}
