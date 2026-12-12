import { Terminal, type ITheme } from "@xterm/xterm";
import { FitAddon } from "@xterm/addon-fit";
import { WebLinksAddon } from "@xterm/addon-web-links";
import { openUrl } from "@tauri-apps/plugin-opener";
import "@xterm/xterm/css/xterm.css";
import { api, Channel, type SessionInfo, type Settings } from "./api";

const THEME: ITheme = {
  background: "#0d1117",
  foreground: "#e6edf3",
  cursor: "#e6edf3",
  cursorAccent: "#0d1117",
  selectionBackground: "#264f78",
  black: "#484f58",
  red: "#ff7b72",
  green: "#3fb950",
  yellow: "#d29922",
  blue: "#58a6ff",
  magenta: "#bc8cff",
  cyan: "#39c5cf",
  white: "#b1bac4",
  brightBlack: "#6e7681",
  brightRed: "#ffa198",
  brightGreen: "#56d364",
  brightYellow: "#e3b341",
  brightBlue: "#79c0ff",
  brightMagenta: "#d2a8ff",
  brightCyan: "#56d4dd",
  brightWhite: "#ffffff",
};

const ACK_BATCH = 32 * 1024;

function toBytes(data: unknown): Uint8Array {
  if (data instanceof ArrayBuffer) return new Uint8Array(data);
  if (ArrayBuffer.isView(data)) return new Uint8Array(data.buffer, data.byteOffset, data.byteLength);
  if (Array.isArray(data)) return Uint8Array.from(data as number[]);
  return new TextEncoder().encode(String(data));
}

export class TerminalTab {
  readonly kind = "term";
  readonly el: HTMLDivElement;
  readonly term: Terminal;
  private fit = new FitAddon();
  private pendingAck = 0;
  private ackTimer = 0;
  private writeBuf = "";
  private writing = false;
  private resizeTimer = 0;
  private observer: ResizeObserver;
  private opened = false;
  alive: boolean;
  title: string;
  onTitle: (t: string) => void = () => {};
  onExitKey: () => void = () => {};

  constructor(readonly session: SessionInfo, settings: Settings) {
    this.alive = session.alive;
    this.title = session.title;
    this.el = document.createElement("div");
    this.el.className = "pane term-pane";
    this.term = new Terminal({
      fontFamily: settings.fontFamily,
      fontSize: settings.fontSize,
      theme: THEME,
      scrollback: 5000,
      cursorBlink: true,
      allowProposedApi: false,
      macOptionIsMeta: false,
      rightClickSelectsWord: false,
    });
    this.term.loadAddon(this.fit);
    this.term.loadAddon(new WebLinksAddon((_e, uri) => void openUrl(uri)));

    this.term.onData((d) => {
      if (!this.alive) {
        this.onExitKey();
        return;
      }
      this.send(d);
    });
    this.term.onResize(({ rows, cols }) => {
      void api.resizeSession(this.session.id, rows, cols);
    });
    this.term.onTitleChange((t) => {
      if (t.trim()) {
        this.title = t.trim();
        this.onTitle(this.title);
      }
    });
    this.term.attachCustomKeyEventHandler((e) => {
      if (e.type !== "keydown") return true;
      const ctrl = e.ctrlKey && !e.altKey && !e.metaKey;
      // Ctrl+C copies when there is a selection; otherwise it is SIGINT.
      if (ctrl && !e.shiftKey && e.key === "c" && this.term.hasSelection()) {
        void navigator.clipboard.writeText(this.term.getSelection());
        this.term.clearSelection();
        return false;
      }
      if (ctrl && e.shiftKey && e.key.toLowerCase() === "c") {
        if (this.term.hasSelection()) void navigator.clipboard.writeText(this.term.getSelection());
        return false;
      }
      // Ctrl+V / Ctrl+Shift+V: let the browser fire a native paste event, which xterm handles.
      if (ctrl && e.key.toLowerCase() === "v") return false;
      // Leave app-level shortcuts to the panel.
      if (ctrl && e.shiftKey && ["t", "w"].includes(e.key.toLowerCase())) return false;
      if (e.ctrlKey && e.key === "Tab") return false;
      return true;
    });
    this.el.addEventListener("contextmenu", (e) => {
      e.preventDefault();
      if (this.term.hasSelection()) {
        void navigator.clipboard.writeText(this.term.getSelection());
        this.term.clearSelection();
      } else {
        navigator.clipboard.readText().then((t) => t && this.term.paste(t)).catch(() => {});
      }
    });

    this.observer = new ResizeObserver(() => {
      clearTimeout(this.resizeTimer);
      this.resizeTimer = window.setTimeout(() => this.refit(), 40);
    });
  }

  /** Open xterm in its container and attach to the Rust session (snapshot + live output). */
  async mount(container: HTMLElement) {
    container.appendChild(this.el);
    this.term.open(this.el);
    this.opened = true;
    this.observer.observe(this.el);
    this.refit();
    const ch = new Channel<ArrayBuffer>();
    ch.onmessage = (data) => {
      const bytes = toBytes(data);
      this.term.write(bytes, () => this.ack(bytes.length));
    };
    await api.attachSession(this.session.id, this.term.rows, this.term.cols, ch);
  }

  private ack(n: number) {
    this.pendingAck += n;
    if (this.pendingAck >= ACK_BATCH) {
      this.flushAck();
    } else if (!this.ackTimer) {
      this.ackTimer = window.setTimeout(() => this.flushAck(), 16);
    }
  }

  private flushAck() {
    clearTimeout(this.ackTimer);
    this.ackTimer = 0;
    const n = this.pendingAck;
    this.pendingAck = 0;
    if (n > 0) void api.ackSession(this.session.id, n);
  }

  /** Writes are serialized so keystrokes never reorder across async IPC calls. */
  private send(d: string) {
    this.writeBuf += d;
    if (this.writing) return;
    this.writing = true;
    const pump = async () => {
      while (this.writeBuf) {
        const chunk = this.writeBuf;
        this.writeBuf = "";
        try {
          await api.writeSession(this.session.id, chunk);
        } catch {
          break;
        }
      }
      this.writing = false;
    };
    void pump();
  }

  refit() {
    if (!this.opened || this.el.offsetParent === null) return;
    try {
      this.fit.fit();
    } catch {
      /* not visible yet */
    }
  }

  focus() {
    this.term.focus();
  }

  applySettings(s: Settings) {
    this.term.options.fontFamily = s.fontFamily;
    this.term.options.fontSize = s.fontSize;
    this.refit();
  }

  markExited() {
    this.alive = false;
  }

  dispose() {
    this.observer.disconnect();
    this.flushAck();
    this.term.dispose();
    this.el.remove();
  }
}
