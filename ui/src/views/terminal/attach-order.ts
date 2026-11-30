/**
 * The order terminals attach in (W21-R02): the one in view first, the others after it, one at a time.
 *
 * Every tab's view attaches to its session, and a session's replay is up to 256 KiB. Attached all at
 * once, ten tabs' replays share the link, and the one in view has its scrollback, and then what its
 * shell says next, behind the others' (docs/wire.md, "A terminal's screen first"). So a view asks for
 * its turn before it opens its socket. One in view never waits: it attaches at once, whatever else is
 * attaching. The others go one at a time, in the order they asked, each once nothing is attaching:
 * the one before it has its replay drawn, or its socket has closed.
 */
export interface AttachOrder {
  /**
   * `go` is called when it's `id`'s turn: now when it's in view, else once nothing is attaching.
   * What it returns is `id` leaving: it gives up its place, or its turn if it has it.
   */
  ask(id: string, inView: () => boolean, go: () => void): () => void;
  /** `id` has its replay drawn, or its socket closed: its turn is over. */
  done(id: string): void;
  /** `id` came into view: it goes now, if it's still waiting. */
  shown(id: string): void;
}

/**
 * Maximum time any single tab may hold the global attach turn before its turn is automatically
 * released so a stalled tab can never head-of-line block tabs 2..N.
 */
export const MAX_ATTACH_TURN_MS = 1500;

export function attachOrder(maxTurnMs = MAX_ATTACH_TURN_MS): AttachOrder {
  const waiting: { id: string; go: () => void }[] = [];
  const attaching = new Set<string>();
  const timers = new Map<string, ReturnType<typeof setTimeout>>();
  let looking = false;

  const clearTimer = (id: string) => {
    const timer = timers.get(id);
    if (timer !== undefined) {
      clearTimeout(timer);
      timers.delete(id);
    }
  };

  const release = (id: string) => {
    clearTimer(id);
    if (attaching.delete(id)) next();
  };

  const start = (id: string, go: () => void) => {
    clearTimer(id);
    attaching.add(id);
    if (maxTurnMs > 0) {
      const timer = setTimeout(() => release(id), maxTurnMs);
      // Do not keep Node test processes alive on an uncompleted turn timer.
      const maybeHandle: unknown = timer;
      if (typeof maybeHandle === "object" && maybeHandle !== null) {
        const unref: unknown = Reflect.get(maybeHandle, "unref");
        if (typeof unref === "function") unref.call(maybeHandle);
      }
      timers.set(id, timer);
    }
    try {
      go();
    } catch (err) {
      release(id);
      throw err;
    }
  };
  /** The first waiting goes, if nothing is attaching. Looked at once the task's asks are all in: views made together ask together. */
  const next = () => {
    if (looking) return;
    looking = true;
    queueMicrotask(() => {
      looking = false;
      if (attaching.size > 0) return;
      const first = waiting.shift();
      if (first) start(first.id, first.go);
    });
  };
  const leave = (id: string) => {
    const at = waiting.findIndex((w) => w.id === id);
    if (at >= 0) waiting.splice(at, 1);
    release(id);
  };
  return {
    ask(id, inView, go) {
      leave(id);
      if (inView()) start(id, go);
      else {
        waiting.push({ id, go });
        next();
      }
      return () => leave(id);
    },
    done(id) {
      release(id);
    },
    shown(id) {
      const at = waiting.findIndex((w) => w.id === id);
      const mine = at >= 0 ? waiting.splice(at, 1)[0] : undefined;
      if (mine) start(mine.id, mine.go);
    },
  };
}

/** The page's terminals' one order. */
export const terminalsAttach = attachOrder();
