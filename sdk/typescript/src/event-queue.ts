export type LaggedEvent = {
  type: "lagged";
  from_seq: number;
  to_seq: number;
  session_id?: string | null;
  session_epoch?: string | null;
};

export const DEFAULT_MAX_BUFFER_SIZE = 1024;

export function assertValidMaxBuffer(maxBuffer: number | undefined): number {
  const value = maxBuffer ?? DEFAULT_MAX_BUFFER_SIZE;
  if (!Number.isInteger(value) || value < 1) {
    throw new RangeError(`maxBuffer must be a positive integer, got ${String(maxBuffer)}`);
  }
  return value;
}

function isLaggedMarker(value: unknown): value is LaggedEvent {
  return (
    value !== null &&
    typeof value === "object" &&
    (value as { type?: unknown }).type === "lagged" &&
    typeof (value as { from_seq?: unknown }).from_seq === "number" &&
    typeof (value as { to_seq?: unknown }).to_seq === "number"
  );
}

interface DropRange {
  hasDropped: boolean;
  fromSeq: number | undefined;
  toSeq: number | undefined;
  sessionId: string | null | undefined;
  sessionEpoch: string | null | undefined;
}

function emptyDropRange(): DropRange {
  return {
    hasDropped: false,
    fromSeq: undefined,
    toSeq: undefined,
    sessionId: undefined,
    sessionEpoch: undefined,
  };
}

function mergeSeq(range: DropRange, seq: number | undefined): void {
  range.hasDropped = true;
  if (typeof seq === "number") {
    range.fromSeq = range.fromSeq === undefined ? seq : Math.min(range.fromSeq, seq);
    range.toSeq = range.toSeq === undefined ? seq : Math.max(range.toSeq, seq);
  }
}

function mergeLaggedInto(range: DropRange, lagged: LaggedEvent): void {
  range.hasDropped = true;
  range.fromSeq =
    range.fromSeq === undefined ? lagged.from_seq : Math.min(range.fromSeq, lagged.from_seq);
  range.toSeq = range.toSeq === undefined ? lagged.to_seq : Math.max(range.toSeq, lagged.to_seq);
  if (range.sessionId === undefined && lagged.session_id !== undefined) {
    range.sessionId = lagged.session_id;
  }
  if (range.sessionEpoch === undefined && lagged.session_epoch !== undefined) {
    range.sessionEpoch = lagged.session_epoch;
  }
}

function toLaggedEvent(range: DropRange): LaggedEvent {
  const marker: LaggedEvent = {
    type: "lagged",
    from_seq: range.fromSeq ?? 0,
    to_seq: range.toSeq ?? 0,
  };
  if (range.sessionId !== undefined) marker.session_id = range.sessionId;
  if (range.sessionEpoch !== undefined) marker.session_epoch = range.sessionEpoch;
  return marker;
}

/**
 * Bounded single-consumer async queue with merged `lagged` gap tracking and a
 * reserved terminal slot so completion events are never evicted under pressure.
 */
export class BoundedEventQueue<T extends LaggedEvent | object> {
  private readonly items: T[] = [];
  private readonly headDrop = emptyDropRange();
  private terminalItem: T | undefined;
  private hasTerminal = false;
  private errorValue: unknown;
  private hasError = false;
  private ended = false;
  private done = false;
  private closed = false;
  private waiter: (() => void) | undefined;

  constructor(
    private readonly maxSize: number,
    private readonly getSeq: (item: T) => number | undefined,
    private readonly getMeta: (item: T) => { session_id?: string | null; session_epoch?: string | null },
    private readonly onOverflow?: (marker: LaggedEvent) => void,
  ) {}

  get isEnded(): boolean {
    return this.ended || this.closed;
  }

  get isClosed(): boolean {
    return this.closed;
  }

  get bufferedCount(): number {
    return this.items.length + (this.hasTerminal ? 1 : 0) + (this.headDrop.hasDropped ? 1 : 0);
  }

  push(item: T): void {
    if (this.ended || this.closed) return;
    if (this.items.length >= this.maxSize) {
      this.evictOldest();
    }
    this.items.push(item);
    this.wake();
  }

  pushLagged(lagged: LaggedEvent): void {
    if (this.ended || this.closed) return;
    if (this.items.length === 0) {
      mergeLaggedInto(this.headDrop, lagged);
      this.wake();
      return;
    }
    const tail = this.items[this.items.length - 1];
    if (isLaggedMarker(tail)) {
      tail.from_seq = Math.min(tail.from_seq, lagged.from_seq);
      tail.to_seq = Math.max(tail.to_seq, lagged.to_seq);
      if (tail.session_id === undefined && lagged.session_id !== undefined) {
        tail.session_id = lagged.session_id;
      }
      if (tail.session_epoch === undefined && lagged.session_epoch !== undefined) {
        tail.session_epoch = lagged.session_epoch;
      }
      this.wake();
      return;
    }
    if (this.items.length >= this.maxSize) {
      this.evictOldest();
    }
    this.items.push(lagged as T);
    this.wake();
  }

  finish(terminal?: T): void {
    if (this.ended || this.closed) return;
    this.ended = true;
    if (terminal !== undefined) {
      this.terminalItem = terminal;
      this.hasTerminal = true;
    }
    this.wake();
  }

  fail(err: unknown): void {
    if (this.ended || this.closed) return;
    this.ended = true;
    this.errorValue = err;
    this.hasError = true;
    this.terminalItem = undefined;
    this.hasTerminal = false;
    this.items.length = 0;
    this.resetHeadDrop();
    this.wake();
  }

  closeEarly(): void {
    if (this.closed) return;
    this.closed = true;
    this.done = true;
    this.items.length = 0;
    this.terminalItem = undefined;
    this.hasTerminal = false;
    this.hasError = false;
    this.errorValue = undefined;
    this.resetHeadDrop();
    this.wake();
  }

  async next(): Promise<IteratorResult<T>> {
    while (true) {
      if (this.closed || this.done) {
        return { value: undefined, done: true };
      }
      if (this.headDrop.hasDropped) {
        const marker = toLaggedEvent(this.headDrop);
        this.resetHeadDrop();
        return { value: marker as T, done: false };
      }
      if (this.items.length > 0) {
        return { value: this.items.shift()!, done: false };
      }
      if (this.hasTerminal) {
        const value = this.terminalItem!;
        this.terminalItem = undefined;
        this.hasTerminal = false;
        this.done = true;
        return { value, done: false };
      }
      if (this.hasError) {
        const err = this.errorValue;
        this.errorValue = undefined;
        this.hasError = false;
        this.done = true;
        throw err;
      }
      if (this.ended) {
        this.done = true;
        return { value: undefined, done: true };
      }
      await new Promise<void>((resolve) => {
        this.waiter = resolve;
      });
    }
  }

  private evictOldest(): void {
    const oldest = this.items.shift();
    if (oldest === undefined) return;
    if (isLaggedMarker(oldest)) {
      mergeLaggedInto(this.headDrop, oldest);
    } else {
      mergeSeq(this.headDrop, this.getSeq(oldest));
      const meta = this.getMeta(oldest);
      if (this.headDrop.sessionId === undefined && meta.session_id !== undefined) {
        this.headDrop.sessionId = meta.session_id;
      }
      if (this.headDrop.sessionEpoch === undefined && meta.session_epoch !== undefined) {
        this.headDrop.sessionEpoch = meta.session_epoch;
      }
    }
    this.onOverflow?.(toLaggedEvent(this.headDrop));
  }

  private resetHeadDrop(): void {
    this.headDrop.hasDropped = false;
    this.headDrop.fromSeq = undefined;
    this.headDrop.toSeq = undefined;
    this.headDrop.sessionId = undefined;
    this.headDrop.sessionEpoch = undefined;
  }

  private wake(): void {
    const resolve = this.waiter;
    this.waiter = undefined;
    resolve?.();
  }
}
