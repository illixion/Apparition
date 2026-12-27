// Settings › At login: whether the Store keeps running without Apparition, and how it runs now
// (desktop/src/host.rs, `host_status`).

/** What to say about a status: the texts' keys, and which buttons go with them. */
export function describeStore(/** @type {any} */ status) {
  const waiting = status.waiting;
  const possible = status.loginItem !== "unavailable";
  const state = !status.running ? "store_not_running"
    : ({ login: "store_runs_login", child: "store_runs_child", terminal: "store_runs_terminal" })[status.run] ?? "store_runs_older";
  /** @type {{key: string, values?: any, kind?: string} | null} */
  let note = null;
  if (waiting) note = { key: waiting.why === "update" ? "store_waiting_update" : "store_waiting_switch", values: { count: waiting.busy } };
  else if (status.loginItem === "needsApproval" && status.atLogin) note = { key: "store_login_needs_approval" };
  else if (!possible) note = { key: { mac: "store_login_only_mac", linux: "store_login_only_linux" }[status.loginReason] ?? "store_login_not_here" };
  return { state, note, possible, checked: possible && !!status.atLogin, allow: status.loginItem === "needsApproval" && !!status.atLogin, replace: !!waiting, busy: waiting?.busy ?? 0 };
}

/** Wires the setting up; returns what draws it again.
 * @param {{find: (role: string) => any, invoke: (command: string, args?: any) => Promise<any>, t: (key: string, values?: any) => string,
 *   setStatus: (element: any, text: string, kind?: string) => void, messageOf: (error: any) => string}} page */
export function storeSetting({ find, invoke, t, setStatus, messageOf }) {
  const box = find("store-login");
  const replace = find("store-replace");
  let changing = false;
  let armed = false;
  let problem = "";
  let busy = 0;
  const draw = (/** @type {any} */ status) => {
    const said = describeStore(status);
    busy = said.busy;
    if (!said.replace) armed = false;
    if (!changing) box.checked = said.checked;
    box.disabled = changing || !said.possible;
    setStatus(find("store-state"), t(said.state));
    // The Store's own words last: why it isn't the login item, or why it didn't start.
    const note = problem || (armed ? t("store_stop_confirm", { count: busy }) : said.note ? t(said.note.key, said.note.values) : status.note || "");
    setStatus(find("store-note"), note, problem || (!armed && !said.note && status.note) ? "error" : "");
    find("store-allow").hidden = !said.allow;
    replace.hidden = !said.replace;
    replace.textContent = armed ? t("stop") : t("stop_it_now");
  };
  const refresh = async () => {
    try { draw(await invoke("host_status")); } catch {}
  };
  const change = async (/** @type {string} */ command, /** @type {any} */ args) => {
    changing = true;
    problem = "";
    box.disabled = replace.disabled = true;
    try { await invoke(command, args); } catch (error) { problem = messageOf(error); }
    changing = replace.disabled = false;
    await refresh();
  };
  box.addEventListener("change", () => change("host_set_at_login", { on: box.checked }));
  replace.addEventListener("click", async () => {
    // Builds would be lost: the first click says so, the second does it.
    if (!armed) {
      armed = true;
      return refresh();
    }
    armed = false;
    await change("host_replace_now", undefined);
  });
  find("store-allow").addEventListener("click", () => invoke("host_open_login_items"));
  return refresh;
}
