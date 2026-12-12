import { invoke, Channel } from "@tauri-apps/api/core";

export interface Profile {
  id: string;
  name: string;
  kind: string;
}

export interface SessionInfo {
  id: number;
  title: string;
  profileId: string;
  kind: string;
  alive: boolean;
}

export interface CustomProfile {
  name: string;
  command: string;
  args: string[];
  env: Record<string, string>;
  cwd?: string | null;
}

export interface Settings {
  defaultProfile: string | null;
  fontFamily: string;
  fontSize: number;
  hotkey: string;
  graceSeconds: number;
  keepPanelWhileSessions: boolean;
  bubbleSize: number;
  panelWidth: number;
  panelHeight: number;
  bubblePos: [number, number] | null;
  bubbleVisible: boolean;
  msys2Roots: string[];
  customProfiles: CustomProfile[];
}

export const api = {
  listProfiles: () => invoke<Profile[]>("list_profiles"),
  createSession: (profileId: string | null, rows: number, cols: number) =>
    invoke<SessionInfo>("create_session", { profileId, rows, cols }),
  listSessions: () => invoke<SessionInfo[]>("list_sessions"),
  attachSession: (id: number, rows: number, cols: number, channel: Channel<ArrayBuffer>) =>
    invoke<void>("attach_session", { id, rows, cols, channel }),
  writeSession: (id: number, data: string) => invoke<void>("write_session", { id, data }),
  resizeSession: (id: number, rows: number, cols: number) => invoke<void>("resize_session", { id, rows, cols }),
  ackSession: (id: number, bytes: number) => invoke<void>("ack_session", { id, bytes }),
  closeSession: (id: number) => invoke<void>("close_session", { id }),
  getSettings: () => invoke<Settings>("get_settings"),
  saveSettings: (settings: Settings) => invoke<void>("save_settings", { settings }),
  settingsPath: () => invoke<string>("settings_path"),
  getUiState: () => invoke<string>("get_ui_state"),
  setUiState: (state: string) => invoke<void>("set_ui_state", { state }),
  panelReady: () => invoke<string | null>("panel_ready"),
  hidePanel: () => invoke<void>("hide_panel"),
};

export { Channel };

export const KIND_ICON: Record<string, string> = {
  pwsh: "❯",
  powershell: "❯",
  cmd: "›",
  git: "⎇",
  wsl: "🐧",
  msys2: "M",
  custom: "★",
  settings: "⚙",
};
