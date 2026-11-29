/**
 * What the head's turn control shows and does. Its icon says what a press does, never just the
 * state: pause while a turn runs, play once it's stopped or paused, reconnect while it's offline.
 */

export type TurnIcon = "pause" | "play" | "reconnect";
export type TurnDo = "reconnect" | "resume" | "stop" | "restart" | "resumeCrashed";

export interface TurnFacts {
  /** Its socket is down, or its machine is away. */
  unavailable: boolean;
  /** Paused at a usage limit. */
  paused: boolean;
  /** A turn runs (or waits for you) and its harness can interrupt it. */
  canStop: boolean;
  /** It has exited and its harness can resume its session. */
  canRestart: boolean;
  /** Its harness crashed while its machine is up, and can be resumed in place under its id. */
  canResume?: boolean;
  /** A turn runs (or waits for you). */
  running: boolean;
}

/** Offline, the control reconnects whatever else is true. Otherwise it resumes a pause, stops a turn,
 *  restarts an exited session or resumes a crashed one. With none of those to do it does nothing, and
 *  its icon still says whether a turn runs. */
export function turnAction(f: TurnFacts): { icon: TurnIcon; does?: TurnDo; action?: string } {
  if (f.unavailable) return { icon: "reconnect", does: "reconnect", action: "Reconnect" };
  if (f.paused) return { icon: "play", does: "resume", action: "Resume now" };
  if (f.canStop) return { icon: "pause", does: "stop", action: "Stop the current turn" };
  if (f.canRestart) return { icon: "play", does: "restart", action: "Restart" };
  if (f.canResume) return { icon: "play", does: "resumeCrashed", action: "Resume" };
  return { icon: f.running ? "pause" : "play" };
}
