// @ts-check
// An Android device's page: install, apps and troubleshooting. Nothing here removes an app.
import { t } from './l10n.js';

/** @param {ParentNode} root @param {string} role @returns {any} */
const $ = (root, role) => root.querySelector(`[data-role="${role}"]`);
const message = (/** @type {any} */ error) => (typeof error === "string" ? error : error?.message ?? String(error));

/**
 * Fills the page in `root` for `device`. Returns what undoes it (the file-drop listener).
 * @param {HTMLElement} root @param {any} device
 * @param {{invoke: Function, listen: Function, replaced: (device: any) => void}} host
 */
export function androidPage(root, device, { invoke, listen, replaced }) {
  const status = $(root, "status");
  const say = (/** @type {string} */ text, kind = "") => {
    status.hidden = !text;
    status.textContent = text;
    status.className = `status ${kind}`.trim();
  };
  const fail = (/** @type {any} */ error) => say(message(error), "error");
  const id = device.id;
  let left = false;
  let installing = false;
  /** @type {{package: string, version: string}[]} */ let apps = [];
  /** @type {string|null} */ let logged = null;

  $(root, "android-name").textContent = device.name;
  const summary = $(root, "android-summary");

  async function loadInfo() {
    const info = await invoke("android_info", { id });
    const gb = (/** @type {number} */ n) => (n / 1e9).toFixed(1);
    const parts = [`Android ${info.android}`];
    if (info.battery != null) parts.push(t(info.charging ? "android_battery_charging" : "android_battery", { level: info.battery }));
    if (info.storageFree != null) parts.push(t("android_storage", { free: gb(info.storageFree), total: gb(info.storageTotal) }));
    parts.push(device.network ? t("android_over_wifi", { address: id }) : t("on_a_cable"));
    summary.textContent = parts.join(" · ");
  }

  const list = $(root, "android-apps");
  const filter = $(root, "android-filter");
  function drawApps() {
    const wanted = filter.value.trim().toLowerCase();
    const shown = apps.filter((app) => app.package.toLowerCase().includes(wanted));
    list.replaceChildren(...shown.map((app) => {
      const item = document.createElement("li");
      const name = document.createElement("span");
      name.className = "android-app";
      name.textContent = app.package;
      const version = document.createElement("span");
      version.className = "choice-meta";
      version.textContent = app.version;
      const button = (/** @type {string} */ key, /** @type {() => Promise<void>} */ action) => {
        const el = document.createElement("button");
        el.type = "button";
        el.className = "link";
        el.textContent = t(key);
        el.addEventListener("click", async () => {
          el.disabled = true;
          try { await action(); } catch (error) { fail(error); }
          el.disabled = false;
        });
        return el;
      };
      item.append(
        name,
        version,
        button("android_open", async () => { await invoke("android_launch", { id, package: app.package }); say(""); }),
        button("android_stop", async () => { await invoke("android_stop", { id, package: app.package }); say(""); }),
        button("android_log_app", async () => { setLogged(app.package); await showLog(); }),
      );
      return item;
    }));
    if (!shown.length) {
      const empty = document.createElement("li");
      empty.className = "empty";
      empty.textContent = t("android_no_apps");
      list.append(empty);
    }
  }
  filter.addEventListener("input", drawApps);

  async function loadApps() {
    apps = await invoke("android_apps", { id });
    drawApps();
  }

  const log = $(root, "android-log");
  const copy = $(root, "android-log-copy");
  function setLogged(/** @type {string|null} */ app) {
    logged = app;
    $(root, "android-log-title").textContent = app ? t("android_log_of", { app }) : t("android_log");
    $(root, "android-log-all").hidden = !app;
    log.hidden = copy.hidden = true;
  }
  async function showLog() {
    const text = await invoke("android_logs", { id, package: logged });
    log.textContent = text;
    log.hidden = copy.hidden = false;
    log.scrollTop = log.scrollHeight;
    log.scrollIntoView({ block: "nearest" });
    say("");
  }

  /** Runs a button's action with it disabled, saying what failed. */
  const on = (/** @type {string} */ role, /** @type {(button: HTMLButtonElement) => Promise<void>} */ action) => {
    const button = $(root, role);
    button.addEventListener("click", async () => {
      button.disabled = true;
      button.setAttribute("aria-busy", "true");
      try { await action(button); } catch (error) { fail(error); }
      button.disabled = false;
      button.removeAttribute("aria-busy");
    });
  };

  async function install(/** @type {string|null} */ path) {
    if (installing) return;
    installing = true;
    $(root, "android-install").disabled = true;
    say(t("android_installing", { device: device.name }));
    try {
      const name = await invoke("android_install", { id, path });
      say(name ? t("android_installed", { name }) : "", "good");
      if (name) await loadApps();
    } catch (error) {
      fail(error);
    }
    installing = false;
    $(root, "android-install").disabled = false;
  }
  $(root, "android-install").addEventListener("click", () => install(null));
  on("android-refresh", async () => { await Promise.all([loadInfo(), loadApps()]); say(""); });
  on("android-screenshot", async () => say(t("android_saved", { path: await invoke("android_screenshot", { id }) }), "good"));
  on("android-log-show", showLog);
  on("android-log-copy", async () => { await navigator.clipboard.writeText(log.textContent); });
  $(root, "android-log-all").addEventListener("click", () => { setLogged(null); showLog().catch(fail); });

  $(root, "android-wifi").hidden = device.network;
  on("android-wifi", async () => {
    say(t("android_wifi_starting"));
    const next = await invoke("android_enable_wifi", { id });
    if (!left) replaced(next);
  });

  // Restarting takes two presses: a page can't ask with a dialog here.
  let armed = false;
  on("android-reboot", async (button) => {
    if (!armed) {
      armed = true;
      button.textContent = t("android_restart_confirm");
      return;
    }
    armed = false;
    button.textContent = t("android_restart");
    await invoke("android_reboot", { id });
    say(t("android_restarting", { device: device.name }));
  });

  const dropped = listen("tauri://drag-drop", (/** @type {any} */ event) => {
    const apk = (event.payload?.paths ?? []).find((/** @type {string} */ p) => p.toLowerCase().endsWith(".apk"));
    // Not while another view covers this one.
    if (apk && root.offsetParent) install(apk);
  });

  list.textContent = t("android_loading");
  Promise.all([loadInfo(), loadApps()]).catch((error) => {
    list.replaceChildren();
    fail(error);
  });

  return () => {
    left = true;
    dropped.then((/** @type {() => void} */ stop) => stop());
  };
}
