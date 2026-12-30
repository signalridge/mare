export interface TransportCloseInfo {
  reason?: string;
  exitCode?: number | null;
  signal?: NodeJS.Signals | null;
  stderrTail?: string;
  error?: Error;
}

export interface Transport {
  send(line: string): void | Promise<void>;
  onMessage(listener: (line: string) => void): () => void;
  onClose(listener: (info: TransportCloseInfo) => void): () => void;
  close(): Promise<void>;
}
