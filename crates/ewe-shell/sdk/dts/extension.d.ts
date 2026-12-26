export function call<T = unknown>(method: string, data?: unknown): Promise<T>;
export function onHostEvent<T = unknown>(name: string, fn: (data: T) => void): () => void;
export function onCleanup(fn: () => void): void;
export function useInterval(fn: () => void, ms: number): () => void;
export function useTimeout(fn: () => void, ms: number): () => void;
export function usePanelProps<T extends object = Record<string, unknown>>(): Readonly<T & { blockId: string }>;
export interface PanelStorage {
  get(key: string): Promise<unknown>;
  set(key: string, value: unknown): Promise<{ ok: boolean }>;
  remove(key: string): Promise<{ ok: boolean; removed: boolean }>;
}
export function useStorage(): PanelStorage;
