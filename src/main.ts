import "./styles.css";
import { listen } from "@tauri-apps/api/event";
import { api, KIND_ICON, type Profile, type SessionInfo, type Settings } from "./api";
import { TerminalTab } from "./terminal";
import { SettingsTab, escapeHtml } from "./settings";

type Tab = TerminalTab | SettingsTab;

interface SavedTab {
  type: "term";
  sessionId: number;
}
interface UiState {
  tabs: SavedTab[];
  active: number;
}

const $ = <T extends HTMLElement>(sel: string) => document.querySelector<T>(sel)!;
const tabsEl = $("#tabs");
const panesEl = $("#panes");
const menuEl = $("#menu");
const menuSearch = $<HTMLInputElement>("#menu-search");
const menuItems = $("#menu-items");

let settings: Settings;
let profiles: Profile[] = [];
let tabs: Tab[] = [];
let active = -1;
let saveTimer = 0;
// Tabs are mounted lazily on first activation, so hidden terminals are never
// attached at a wrong size (which would resize the background shell).
const mounted = new WeakSet<Tab>();

async function ensureMounted(t: Tab) {
  if (mounted.has(t)) return;
  mounted.add(t);
  await t.mount(panesEl);
}

// ---------------------------------------------------------------- state persistence

function persist() {
  clearTimeout(saveTimer);
  saveTimer = window.setTimeout(() => {
    const state: UiState = {
      tabs: tabs.flatMap<SavedTab>((t) => (t instanceof TerminalTab ? [{ type: "term", sessionId: t.session.id }] : [])),
      active: Math.max(0, tabs.filter((t) => t instanceof TerminalTab).indexOf(tabs[active] as TerminalTab)),
    };
    void api.setUiState(JSON.stringify(state));
  }, 300);
}

// ---------------------------------------------------------------- tabs

function tabIcon(t: Tab) {
  if (t instanceof TerminalTab) return KIND_ICON[t.session.kind] ?? "›";
  return KIND_ICON.settings;
}

function tabTitle(t: Tab) {
  return t.title;
}

function renderTabs() {
  tabsEl.innerHTML = "";
  tabs.forEach((t, i) => {
    const b = document.createElement("div");
    b.className = "tab" + (i === active ? " active" : "") + (t instanceof TerminalTab && !t.alive ? " dead" : "");
    b.setAttribute("role", "tab");
    b.title = tabTitle(t);
    b.innerHTML = `<span class="tab-icon">${escapeHtml(tabIcon(t))}</span><span class="tab-title">${escapeHtml(tabTitle(t))}</span><button class="tab-close" title="Close (Ctrl+Shift+W)">×</button>`;
    b.addEventListener("mousedown", (e) => {
      if (e.button === 1) {
        e.preventDefault();
        void closeTab(i);
      }
    });
    b.addEventListener("click", (e) => {
      if ((e.target as HTMLElement).classList.contains("tab-close")) void closeTab(i);
      else void activate(i);
    });
    tabsEl.appendChild(b);
  });
}

async function activate(i: number) {
  if (i < 0 || i >= tabs.length) return;
  active = i;
  panesEl.classList.remove("empty");
  tabs.forEach((t, j) => t.el.classList.toggle("visible", j === i));
  renderTabs();
  const t = tabs[i];
  await ensureMounted(t);
  requestAnimationFrame(() => {
    t.refit();
    t.focus();
  });
  tabsEl.children[i]?.scrollIntoView({ block: "nearest", inline: "nearest" });
  persist();
}

async function addTab(t: Tab) {
  tabs.push(t);
  await activate(tabs.length - 1);
}

function wireTerminal(t: TerminalTab) {
  t.onTitle = () => renderTabs();
  t.onExitKey = () => void closeTab(tabs.indexOf(t));
}

async function newTerminal(profileId: string | null = null) {
  let info: SessionInfo;
  try {
    // Estimate the size; the real size is sent on attach after fitting.
    info = await api.createSession(profileId, 24, 80);
  } catch (e) {
    toast(String(e));
    return;
  }
  const t = new TerminalTab(info, settings);
  wireTerminal(t);
  await addTab(t);
}

function openSettings() {
  const i = tabs.findIndex((t) => t.kind === "settings");
  if (i >= 0) return void activate(i);
  const t = new SettingsTab(settings, profiles);
  t.onSaved = (s) => {
    settings = s;
    tabs.forEach((x) => x instanceof TerminalTab && x.applySettings(s));
  };
  void addTab(t);
}

function closeTab(i: number) {
  const t = tabs[i];
  if (!t) return;
  if (t instanceof TerminalTab) void api.closeSession(t.session.id);
  t.dispose();
  tabs.splice(i, 1);
  if (tabs.length === 0) {
    active = -1;
    renderTabs();
    persist();
    panesEl.classList.add("empty");
    return;
  }
  void activate(Math.min(i, tabs.length - 1));
}

// ---------------------------------------------------------------- launcher menu

interface MenuEntry {
  label: string;
  icon: string;
  hint?: string;
  run: () => void;
}

let menuSel = 0;
let menuList: MenuEntry[] = [];

function menuEntries(q: string): MenuEntry[] {
  const shells: MenuEntry[] = profiles.map((p) => ({
    label: p.name,
    icon: KIND_ICON[p.kind] ?? "›",
    hint: p.id === settings.defaultProfile ? "default" : undefined,
    run: () => void newTerminal(p.id),
  }));
  const extra: MenuEntry[] = [
    { label: "Settings", icon: KIND_ICON.settings, run: openSettings },
  ];
  const all = [...shells, ...extra];
  const s = q.trim().toLowerCase();
  return s ? all.filter((e) => e.label.toLowerCase().includes(s)) : all;
}

function renderMenu() {
  menuList = menuEntries(menuSearch.value);
  menuSel = Math.min(menuSel, Math.max(0, menuList.length - 1));
  const shellCount = menuSearch.value ? -1 : profiles.length;
  menuItems.innerHTML = menuList
    .map(
      (e, i) =>
        (i === shellCount ? '<div class="menu-sep"></div>' : "") +
        `<div class="menu-item${i === menuSel ? " sel" : ""}" data-i="${i}"><span class="mi-icon">${escapeHtml(e.icon)}</span><span>${escapeHtml(e.label)}</span>${e.hint ? `<span class="mi-hint">${e.hint}</span>` : ""}</div>`,
    )
    .join("") || '<div class="menu-empty">No matches</div>';
}

function openMenu() {
  menuEl.classList.remove("hidden");
  menuSearch.value = "";
  menuSel = 0;
  renderMenu();
  menuSearch.focus();
}

function closeMenu() {
  if (menuEl.classList.contains("hidden")) return;
  menuEl.classList.add("hidden");
  tabs[active]?.focus();
}

function runMenu(i: number) {
  const e = menuList[i];
  closeMenu();
  e?.run();
}

menuSearch.addEventListener("input", () => {
  menuSel = 0;
  renderMenu();
});
menuSearch.addEventListener("keydown", (e) => {
  if (e.key === "ArrowDown") menuSel = Math.min(menuSel + 1, menuList.length - 1);
  else if (e.key === "ArrowUp") menuSel = Math.max(menuSel - 1, 0);
  else if (e.key === "Enter") return runMenu(menuSel);
  else if (e.key === "Escape") return closeMenu();
  else return;
  e.preventDefault();
  renderMenu();
});
menuItems.addEventListener("click", (e) => {
  const item = (e.target as HTMLElement).closest<HTMLElement>(".menu-item");
  if (item) runMenu(Number(item.dataset.i));
});
document.addEventListener("mousedown", (e) => {
  const t = e.target as HTMLElement;
  if (!menuEl.contains(t) && !t.closest("#btn-menu")) closeMenu();
});

// ---------------------------------------------------------------- misc UI

let toastTimer = 0;
function toast(msg: string) {
  let el = document.querySelector<HTMLDivElement>(".toast");
  if (!el) {
    el = document.createElement("div");
    el.className = "toast";
    document.body.appendChild(el);
  }
  el.textContent = msg;
  el.classList.add("show");
  clearTimeout(toastTimer);
  toastTimer = window.setTimeout(() => el!.classList.remove("show"), 3000);
}

$("#btn-new").addEventListener("click", () => void newTerminal());
$("#btn-menu").addEventListener("click", () => (menuEl.classList.contains("hidden") ? openMenu() : closeMenu()));
$("#btn-hide").addEventListener("click", () => void api.hidePanel());
panesEl.addEventListener("dblclick", (e) => {
  if (tabs.length === 0 && e.target === panesEl) void newTerminal();
});

window.addEventListener("keydown", (e) => {
  const k = e.key.toLowerCase();
  if (e.ctrlKey && e.shiftKey && k === "t") void newTerminal();
  else if (e.ctrlKey && e.shiftKey && k === "w") void closeTab(active);
  else if (e.ctrlKey && e.key === "Tab" && tabs.length) void activate((active + (e.shiftKey ? -1 : 1) + tabs.length) % tabs.length);
  else if (e.key === "Escape" && !menuEl.classList.contains("hidden")) closeMenu();
  else return;
  e.preventDefault();
});

// ---------------------------------------------------------------- startup

async function restore() {
  const [s, sessions, raw] = await Promise.all([api.getSettings(), api.listSessions(), api.getUiState()]);
  settings = s;
  api.listProfiles().then((p) => (profiles = p)).catch(() => {});

  let state: UiState = { tabs: [], active: 0 };
  try {
    if (raw) state = JSON.parse(raw);
  } catch {
    /* ignore corrupt state */
  }
  const byId = new Map(sessions.map((x) => [x.id, x]));
  const used = new Set<number>();
  for (const st of state.tabs ?? []) {
    if (st.type === "term" && byId.has(st.sessionId)) {
      const t = new TerminalTab(byId.get(st.sessionId)!, settings);
      wireTerminal(t);
      tabs.push(t);
      used.add(st.sessionId);
    }
  }
  for (const x of sessions) {
    if (!used.has(x.id)) {
      const t = new TerminalTab(x, settings);
      wireTerminal(t);
      tabs.push(t);
    }
  }
  if (tabs.length) await activate(Math.min(Math.max(0, state.active ?? 0), tabs.length - 1));
  return tabs.length;
}

async function runAction(action: string | null) {
  if (action === "new-terminal") await newTerminal();
  else if (action === "settings") openSettings();
}

listen<{ id: number; code: number }>("session-exit", (e) => {
  const t = tabs.find((x) => x instanceof TerminalTab && x.session.id === e.payload.id) as TerminalTab | undefined;
  t?.markExited();
  renderTabs();
});
listen<string>("panel-action", (e) => void runAction(e.payload));
listen("panel-shown", () => {
  const t = tabs[active];
  if (t) requestAnimationFrame(() => (t.refit(), t.focus()));
});

(async () => {
  const count = await restore().catch((e) => {
    toast(String(e));
    return 0;
  });
  const action = await api.panelReady();
  if (action) await runAction(action);
  else if (count === 0) await newTerminal();
})();
