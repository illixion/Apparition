// @ts-check

/** @typedef {{en: string, translations?: Record<string, {value: string}>}} Entry */
/** @type {Record<string, Entry>} */
let catalog = {};
let language = "en";

const placeholder = /\{([A-Za-z_][A-Za-z0-9_]*)\}/g;
const supported = new Set(["en", "de", "ja", "ru"]);

/** @param {string} key */
function message(key) {
  const entry = catalog[key];
  return entry?.translations?.[language]?.value ?? entry?.en;
}

/** @param {string} key @param {Record<string, unknown>} [args] */
export function t(key, args = {}) {
  return (message(key) ?? key).replace(placeholder, (token, name) =>
    Object.hasOwn(args, name) ? String(args[name]) : token);
}

/** @param {ParentNode} root */
function localize(root) {
  for (const template of root.querySelectorAll("template")) localize(template.content);
  for (const element of root.querySelectorAll("[data-l10n]")) {
    const value = message(element.getAttribute("data-l10n") ?? "");
    if (value == null) continue;
    const children = new Map(Array.from(element.children, child => [child.getAttribute("data-l10n-slot"), child]));
    // Keep the original nodes (with their IDs and event handlers) and insert only text from the catalog.
    const fragments = value.split(placeholder);
    element.replaceChildren(...fragments.map((part, index) =>
      index % 2 === 0 ? part : children.get(part) ?? ("{" + part + "}")));
  }
  for (const attribute of ["aria-label", "title", "placeholder"]) {
    for (const element of root.querySelectorAll("[data-l10n-" + attribute + "]")) {
      const value = message(element.getAttribute("data-l10n-" + attribute) ?? "");
      if (value != null) element.setAttribute(attribute, value);
    }
  }
}

/** @param {Record<string, Entry>} entries @param {readonly string[]} locales */
export function setLocalization(entries, locales) {
  catalog = entries;
  language = locales.map(locale => locale.toLowerCase().split(/[-_]/)[0])
    .find(code => supported.has(code)) ?? "en";
}

/** @param {Document} doc @param {readonly string[]} locales */
export async function loadLocalization(doc, locales) {
  const response = await fetch(new URL("strings.json", import.meta.url));
  if (!response.ok) throw new Error("Could not load the desktop string catalog");
  setLocalization(await response.json(), locales);
  doc.documentElement.lang = language;
  localize(doc);
}
