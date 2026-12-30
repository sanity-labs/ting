/**
 * State to read and watch. Every change replaces `state` with a new value, so
 * comparing by reference is enough to detect one. Any UI layer can bind to this.
 */
export interface Readable<T> {
  readonly state: T;
  /** Calls `listener` after each change. Returns a function that stops it. */
  subscribe(listener: (state: T) => void): () => void;
}

export interface Store<T> extends Readable<T> {
  set(state: T): void;
}

export function createStore<T>(initial: T): Store<T> {
  let state = initial;
  const listeners = new Set<(state: T) => void>();
  return {
    get state() {
      return state;
    },
    set(next) {
      if (Object.is(next, state)) return;
      state = next;
      for (const listener of [...listeners]) {
        // A listener that changed the state again has already notified everyone.
        if (state !== next) return;
        try {
          listener(next);
        } catch (err) {
          // One broken listener must not stop the others, but should be seen.
          queueMicrotask(() => {
            throw err;
          });
        }
      }
    },
    subscribe(listener) {
      const own = (value: T) => listener(value);
      listeners.add(own);
      return () => void listeners.delete(own);
    },
  };
}
