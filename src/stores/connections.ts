import { create } from "zustand";
import { errorMessage } from "@/lib/error";
import { ipc } from "@/lib/ipc";
import type { ConnectionConfig, ConnectionInput, ConnectionSecrets } from "@/lib/types";

interface ConnectionsState {
  connections: ConnectionConfig[];
  loaded: boolean;
  error: string | null;
  load: () => Promise<void>;
  /**
   * 新建或更新；失败时抛出错误，由表单展示。
   * `secrets` 是表单里这次填写的凭据（缺省表示不改动已存的），只经 IPC 进钥匙串。
   */
  save: (input: ConnectionInput, secrets?: ConnectionSecrets | null) => Promise<ConnectionConfig>;
  duplicate: (id: string) => Promise<void>;
  remove: (id: string) => Promise<void>;
}

/** 收藏的排在前面，其余按创建时间先后。 */
function sorted(connections: ConnectionConfig[]): ConnectionConfig[] {
  return [...connections].sort(
    (a, b) => Number(b.favorite) - Number(a.favorite) || a.createdAt - b.createdAt,
  );
}

export const useConnectionsStore = create<ConnectionsState>()((set, get) => ({
  connections: [],
  loaded: false,
  error: null,

  load: async () => {
    try {
      const connections = await ipc.listConnections();
      set({ connections: sorted(connections), loaded: true, error: null });
    } catch (err) {
      // 读不到配置时保留已有列表，并把原因显示出来
      set({ loaded: true, error: errorMessage(err) });
    }
  },

  save: async (input, secrets = null) => {
    const saved = await ipc.saveConnection(input, secrets);
    await get().load();
    return saved;
  },

  duplicate: async (id) => {
    await ipc.duplicateConnection(id);
    await get().load();
  },

  remove: async (id) => {
    await ipc.deleteConnection(id);
    set((state) => ({ connections: state.connections.filter((item) => item.id !== id) }));
  },
}));

export function useConnection(id: string): ConnectionConfig | undefined {
  return useConnectionsStore((state) => state.connections.find((item) => item.id === id));
}
