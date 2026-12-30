import { create } from "zustand";

export type RustDeviceTransport = "ssh" | "wsl" | "docker";
export type RustDeviceStatus = "offline" | "connected" | "failed";

export interface RustDeviceRecord {
  id: string;
  name: string;
  transport: RustDeviceTransport;
  host: string;
  port: number;
  user: string;
  identity_file: string;
  default_dir: string;
  status: RustDeviceStatus;
  remote_info: string;
  last_error: string;
  last_online: number;
  cli_installed?: boolean;
  cli_version?: string;
  logs: string[];
}

interface RemoteDevicesState {
  loaded: boolean;
  loading: boolean;
  busyId: string | null;
  autoReconnect: boolean;
  devices: RustDeviceRecord[];
  activeCloudDeviceId: string | null;
  fetchDevices: () => Promise<void>;
  upsertDevice: (input: {
    id: string;
    name: string;
    transport: RustDeviceTransport;
    host: string;
    port: number;
    user: string;
    identity_file: string;
    default_dir: string;
  }) => Promise<RustDeviceRecord>;
  connectDevice: (id: string) => Promise<RustDeviceRecord | null>;
  installCli: (id: string) => Promise<RustDeviceRecord | null>;
  disconnectDevice: (id: string) => Promise<void>;
  deleteDevice: (id: string) => Promise<void>;
  setAutoReconnect: (enabled: boolean) => Promise<void>;
  setActiveCloudDevice: (id: string | null) => void;
}

const ACTIVE_CLOUD_KEY = "zcode.remote.activeCloudDeviceId";

function loadActiveCloudId(): string | null {
  try {
    const raw = localStorage.getItem(ACTIVE_CLOUD_KEY);
    return raw && raw.trim() ? raw.trim() : null;
  } catch {
    return null;
  }
}

async function apiJson<T>(url: string, init?: RequestInit): Promise<T> {
  const res = await fetch(url, {
    ...init,
    headers: {
      "content-type": "application/json",
      ...(init?.headers ?? {}),
    },
  });
  const data = (await res.json()) as T & { ok?: boolean; error?: string };
  if (!res.ok) {
    throw new Error(data.error || `HTTP ${res.status}`);
  }
  return data;
}

export const useRemoteDevicesStore = create<RemoteDevicesState>((set, get) => ({
  loaded: false,
  loading: false,
  busyId: null,
  autoReconnect: false,
  devices: [],
  activeCloudDeviceId: loadActiveCloudId(),

  fetchDevices: async () => {
    if (get().loading) return;
    set({ loading: true });
    try {
      const reg = await apiJson<{ auto_reconnect?: boolean; devices?: RustDeviceRecord[] }>(
        "/api/devices",
      );
      const list = Array.isArray(reg.devices) ? reg.devices : [];
      const curActive = get().activeCloudDeviceId;
      const validActive =
        curActive && list.some((d) => d.id === curActive && d.status === "connected" && d.cli_installed)
          ? curActive
          : null;
      if (validActive !== curActive) {
        try {
          if (validActive) localStorage.setItem(ACTIVE_CLOUD_KEY, validActive);
          else localStorage.removeItem(ACTIVE_CLOUD_KEY);
        } catch {}
      }
      set({
        loaded: true,
        loading: false,
        autoReconnect: Boolean(reg.auto_reconnect),
        devices: list,
        activeCloudDeviceId: validActive,
      });
    } catch {
      set({ loaded: true, loading: false });
    }
  },

  upsertDevice: async (input) => {
    const res = await apiJson<{ ok: boolean; device: RustDeviceRecord }>("/api/devices", {
      method: "POST",
      body: JSON.stringify(input),
    });
    const dev = res.device;
    set((s) => {
      const idx = s.devices.findIndex((d) => d.id === dev.id);
      const next = idx >= 0 ? s.devices.map((d, i) => (i === idx ? dev : d)) : [...s.devices, dev];
      return { devices: next };
    });
    return dev;
  },

  connectDevice: async (id) => {
    set({ busyId: id });
    try {
      const res = await apiJson<{ ok: boolean; device: RustDeviceRecord }>("/api/devices/connect", {
        method: "POST",
        body: JSON.stringify({ id }),
      });
      const dev = res.device;
      set((s) => ({
        busyId: null,
        devices: s.devices.map((d) => (d.id === id ? dev : d)),
      }));
      return dev;
    } catch {
      set({ busyId: null });
      return null;
    }
  },

  installCli: async (id) => {
    set({ busyId: id });
    try {
      const res = await apiJson<{ ok: boolean; device: RustDeviceRecord }>(
        "/api/devices/install-cli",
        {
          method: "POST",
          body: JSON.stringify({ id }),
        },
      );
      const dev = res.device;
      set((s) => ({
        busyId: null,
        devices: s.devices.map((d) => (d.id === id ? dev : d)),
      }));
      return dev;
    } catch {
      set({ busyId: null });
      return null;
    }
  },

  disconnectDevice: async (id) => {
    set({ busyId: id });
    try {
      const res = await apiJson<{ ok: boolean; device: RustDeviceRecord }>(
        "/api/devices/disconnect",
        {
          method: "POST",
          body: JSON.stringify({ id }),
        },
      );
      const dev = res.device;
      set((s) => ({
        busyId: null,
        devices: s.devices.map((d) => (d.id === id ? dev : d)),
        activeCloudDeviceId: s.activeCloudDeviceId === id ? null : s.activeCloudDeviceId,
      }));
    } catch {
      set({ busyId: null });
    }
  },

  deleteDevice: async (id) => {
    await apiJson("/api/devices/delete", {
      method: "POST",
      body: JSON.stringify({ id }),
    });
    set((s) => ({
      devices: s.devices.filter((d) => d.id !== id),
      activeCloudDeviceId: s.activeCloudDeviceId === id ? null : s.activeCloudDeviceId,
    }));
  },

  setAutoReconnect: async (enabled) => {
    set({ autoReconnect: enabled });
    await apiJson("/api/devices/settings", {
      method: "POST",
      body: JSON.stringify({ auto_reconnect: enabled }),
    });
  },

  setActiveCloudDevice: (id) => {
    set({ activeCloudDeviceId: id });
    try {
      if (id) localStorage.setItem(ACTIVE_CLOUD_KEY, id);
      else localStorage.removeItem(ACTIVE_CLOUD_KEY);
    } catch {}
  },
}));
