import { events, useConnection } from "@/api/events";
import { useNow } from "@/lib/hooks";
import { Tip } from "@/components/ui/tooltip";

function RetryCountdown({ retryAt }: { retryAt: number }) {
  const now = useNow();
  const s = Math.max(0, Math.ceil((retryAt - now) / 1000));
  return <>Retry {s}s</>;
}

export function ConnectionIndicator({ compact }: { compact?: boolean }) {
  const c = useConnection();
  const retrying = c.state === "closed" && c.retryAt != null;
  const label = c.state === "open" ? "Live" : c.state === "connecting" ? "Connecting" : c.state === "closed" ? (retrying ? "Reconnecting" : "Offline") : "Idle";
  const tip =
    c.state === "open"
      ? "Event stream connected — views update live."
      : c.state === "closed"
        ? `Event stream disconnected (attempt ${c.attempts}). Click to reconnect now.`
        : "Connecting to the event stream…";
  return (
    <Tip content={tip}>
      <button type="button" className="conn" data-state={c.state} onClick={() => events.retryNow()} aria-label={`Event stream: ${label}`} aria-live="polite">
        <i aria-hidden="true" />
        {!compact && <span>{retrying && c.retryAt != null ? <RetryCountdown retryAt={c.retryAt} /> : label}</span>}
      </button>
    </Tip>
  );
}
