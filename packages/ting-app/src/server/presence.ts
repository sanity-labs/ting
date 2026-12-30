import { createClient, type TingClient, type Transport } from "ting-core";

interface Entry {
  client: TingClient;
  sockets: number;
  timer?: NodeJS.Timeout;
}

const RETRY_MS = 2_000;

/**
 * Shows an actor as connected in ting while they have at least one live socket
 * open, sharing one connector lease between all their tabs.
 */
export class Presence {
  readonly #entries = new Map<string, Entry>();

  /** `graceMs` keeps someone connected across a page reload. */
  constructor(private readonly graceMs: number) {}

  enter(account: string, transport: Transport): void {
    let entry = this.#entries.get(account);
    if (entry === undefined) {
      entry = { client: createClient({ transport }), sockets: 0 };
      this.#entries.set(account, entry);
      void this.#hold(account, entry);
    } else if (entry.sockets === 0) {
      clearTimeout(entry.timer);
    }
    entry.sockets += 1;
  }

  leave(account: string): void {
    const entry = this.#entries.get(account);
    if (entry === undefined) return;
    entry.sockets -= 1;
    if (entry.sockets > 0) return;
    entry.timer = setTimeout(() => void this.#drop(account, entry), this.graceMs);
  }

  async close(): Promise<void> {
    await Promise.all([...this.#entries].map(([account, entry]) => this.#drop(account, entry)));
  }

  async #hold(account: string, entry: Entry): Promise<void> {
    const retry = () => {
      if (this.#entries.get(account) !== entry) return;
      setTimeout(() => {
        if (this.#entries.get(account) === entry) void this.#hold(account, entry);
      }, RETRY_MS).unref();
    };
    try {
      await entry.client.connection.hold({ onLost: retry });
    } catch {
      // Ting is down, or a lease from before a crash has not expired yet.
      retry();
    }
  }

  async #drop(account: string, entry: Entry): Promise<void> {
    clearTimeout(entry.timer);
    this.#entries.delete(account);
    await entry.client.close();
  }
}
