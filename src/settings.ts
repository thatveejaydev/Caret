import { enable, disable, isEnabled } from "@tauri-apps/plugin-autostart";
import { openPath } from "@tauri-apps/plugin-opener";
import { api, type Profile, type Settings } from "./api";

export class SettingsTab {
  readonly kind = "settings";
  readonly el: HTMLDivElement;
  readonly title = "Settings";
  onSaved: (s: Settings) => void = () => {};

  constructor(private settings: Settings, private profiles: Profile[]) {
    this.el = document.createElement("div");
    this.el.className = "pane settings-pane";
    this.render();
  }

  private render() {
    const s = this.settings;
    const opts = this.profiles
      .map((p) => `<option value="${p.id}" ${p.id === s.defaultProfile ? "selected" : ""}>${escapeHtml(p.name)}</option>`)
      .join("");
    this.el.innerHTML = `
      <form class="settings">
        <h2>Settings</h2>
        <label>Default shell
          <select name="defaultProfile"><option value="">First detected</option>${opts}</select>
        </label>
        <label>Font family <input name="fontFamily" value="${escapeHtml(s.fontFamily)}" /></label>
        <label>Font size <input name="fontSize" type="number" min="8" max="32" value="${s.fontSize}" /></label>
        <label>Global hotkey <input name="hotkey" value="${escapeHtml(s.hotkey)}" placeholder="e.g. Alt+\` or Ctrl+Shift+Space" /></label>
        <label>Free memory after the panel is hidden for (seconds)
          <input name="graceSeconds" type="number" min="0" max="86400" value="${s.graceSeconds}" />
        </label>
        <label class="check"><input name="keepPanelWhileSessions" type="checkbox" ${s.keepPanelWhileSessions ? "checked" : ""}/>
          Keep the panel in memory while terminals are running (fallback mode)</label>
        <label class="check"><input name="bubbleVisible" type="checkbox" ${s.bubbleVisible ? "checked" : ""}/> Show the floating bubble</label>
        <label class="check"><input name="autostart" type="checkbox" /> Launch Perch when Windows starts</label>
        <div class="row">
          <button type="submit" class="primary">Save</button>
          <button type="button" class="open-json">Open settings.json</button>
          <span class="status"></span>
        </div>
        <p class="hint">Custom shells (<code>customProfiles</code>) and extra MSYS2 locations (<code>msys2Roots</code>) are edited in settings.json and picked up after restarting Perch.</p>
      </form>`;
    const form = this.el.querySelector("form")!;
    const auto = form.querySelector<HTMLInputElement>('[name="autostart"]')!;
    isEnabled().then((v) => (auto.checked = v)).catch(() => {});
    form.querySelector(".open-json")!.addEventListener("click", async () => {
      void openPath(await api.settingsPath());
    });
    form.addEventListener("submit", async (e) => {
      e.preventDefault();
      const f = new FormData(form);
      const next: Settings = {
        ...this.settings,
        defaultProfile: (f.get("defaultProfile") as string) || null,
        fontFamily: (f.get("fontFamily") as string) || this.settings.fontFamily,
        fontSize: Math.min(32, Math.max(8, Number(f.get("fontSize")) || 13)),
        hotkey: (f.get("hotkey") as string).trim(),
        graceSeconds: Math.max(0, Number(f.get("graceSeconds")) || 0),
        keepPanelWhileSessions: f.get("keepPanelWhileSessions") === "on",
        bubbleVisible: f.get("bubbleVisible") === "on",
      };
      const status = form.querySelector(".status")!;
      try {
        await api.saveSettings(next);
        if (auto.checked !== (await isEnabled().catch(() => !auto.checked))) {
          await (auto.checked ? enable() : disable());
        }
        this.settings = next;
        this.onSaved(next);
        status.textContent = "Saved";
      } catch (err) {
        status.textContent = String(err);
      }
      setTimeout(() => (status.textContent = ""), 2500);
    });
  }

  async mount(container: HTMLElement) {
    container.appendChild(this.el);
  }
  focus() {}
  refit() {}
  dispose() {
    this.el.remove();
  }
}

export function escapeHtml(s: string) {
  return s.replace(/[&<>"']/g, (c) => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#39;" })[c]!);
}
