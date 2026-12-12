import type { StoredWorkerEvent } from "../domain/worker-coordination.js";

// An ordinal normally belongs to exactly one event. Preserve Map insertion order for any
// ties in replay data, including when a projection merges workers in a different order.
export interface EventEntry {
  readonly event: StoredWorkerEvent;
  readonly insertion: number;
}

function compare(left: EventEntry, right: EventEntry): number {
  return left.event.ordinal - right.event.ordinal || left.insertion - right.insertion;
}

function firstIndex<T>(items: readonly T[], matches: (item: T) => boolean): number {
  let low = 0, high = items.length;
  while (low < high) {
    const mid = Math.floor((low + high) / 2);
    if (matches(items[mid]!)) high = mid;
    else low = mid + 1;
  }
  return low;
}

const BLOCK_SIZE = 256;

/**
 * Replay and new versions normally append. A resolution can move an arbitrarily old event
 * to the tail. Remove from a small sorted block instead of shifting the whole history or
 * retaining stale versions. Both levels support binary seek.
 */
export class EventOrder {
  private readonly blocks: EventEntry[][] = [];
  size = 0;

  get lastOrdinal(): number | undefined {
    return this.blocks.at(-1)?.at(-1)?.event.ordinal;
  }

  add(entry: EventEntry): void {
    this.size++;
    const tail = this.blocks.at(-1);
    if (tail === undefined || compare(tail.at(-1)!, entry) < 0) {
      if (tail === undefined || tail.length === BLOCK_SIZE) this.blocks.push([entry]);
      else tail.push(entry);
      return;
    }
    const index = firstIndex(this.blocks, (block) => compare(block.at(-1)!, entry) >= 0);
    const block = this.blocks[index]!;
    block.splice(firstIndex(block, (item) => compare(item, entry) >= 0), 0, entry);
    if (block.length > BLOCK_SIZE) this.blocks.splice(index + 1, 0, block.splice(BLOCK_SIZE / 2));
  }

  remove(entry: EventEntry): void {
    const index = firstIndex(this.blocks, (block) => compare(block.at(-1)!, entry) >= 0);
    const block = this.blocks[index]!;
    block.splice(firstIndex(block, (item) => compare(item, entry) >= 0), 1);
    if (block.length === 0) this.blocks.splice(index, 1);
    this.size--;
  }

  *after(cursor: number): Generator<EventEntry> {
    let index = firstIndex(this.blocks, (block) => block.at(-1)!.event.ordinal > cursor);
    if (index === this.blocks.length) return;
    let offset = firstIndex(this.blocks[index]!, (item) => item.event.ordinal > cursor);
    for (; index < this.blocks.length; index++) {
      const block = this.blocks[index]!;
      for (; offset < block.length; offset++) yield block[offset]!;
      offset = 0;
    }
  }
}

interface StreamHead {
  entry: EventEntry;
  stream: Generator<EventEntry>;
}

/** Min-heap of just the first unconsumed entry per worker. No page-sized prefetch per worker. */
export function* mergeEventOrders(orders: EventOrder[], cursor: number): Generator<EventEntry> {
  if (orders.length === 1) {
    yield* orders[0]!.after(cursor);
    return;
  }
  const heap: StreamHead[] = [];
  for (const order of orders) {
    const stream = order.after(cursor);
    const first = stream.next();
    if (!first.done) heap.push({ entry: first.value, stream });
  }
  for (let i = Math.floor(heap.length / 2) - 1; i >= 0; i--) siftDown(heap, i);
  while (heap.length > 0) {
    const head = heap[0]!;
    yield head.entry;
    const next = head.stream.next();
    if (!next.done) head.entry = next.value;
    else {
      const last = heap.pop()!;
      if (heap.length === 0) break;
      heap[0] = last;
    }
    siftDown(heap, 0);
  }
}

function siftDown(heap: StreamHead[], index: number): void {
  const parent = heap[index]!;
  while (index * 2 + 1 < heap.length) {
    let child = index * 2 + 1;
    if (child + 1 < heap.length && compare(heap[child + 1]!.entry, heap[child]!.entry) < 0) child++;
    if (compare(parent.entry, heap[child]!.entry) <= 0) break;
    heap[index] = heap[child]!;
    index = child;
  }
  heap[index] = parent;
}
