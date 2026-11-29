//! The prompts of a turn (A37): agy answers each, and its turn is the newest's to end. One agy turned away as busy goes
//! again, every second, until the turn stops or a newer one goes (ADAPTER:153-215, 9282-9283).

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::outcome::Watch;

/// A prompt agy hasn't answered.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Flight {
    /// Its request's id.
    pub rpc: u64,
    /// The message it carries; none for one of kiln's own.
    pub message: Option<String>,
    pub params: Value,
    /// agy's record as it was before it (A40).
    pub watch: Watch,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Flights {
    open: Vec<Flight>,
    newest: Option<u64>,
    /// Turned away as busy, and when it goes again.
    away: Option<(Flight, i64)>,
}

impl Flights {
    /// A prompt went. One that was to go again isn't: that one is given back.
    pub fn sent(&mut self, flight: Flight) -> Option<Flight> {
        self.newest = Some(flight.rpc);
        self.open.push(flight);
        self.away.take().map(|(f, _)| f)
    }

    /// agy answered: the prompt, and whether it's the newest, whose answer is the turn's.
    pub fn answered(&mut self, rpc: u64) -> Option<(Flight, bool)> {
        let at = self.open.iter().position(|f| f.rpc == rpc)?;
        Some((self.open.remove(at), self.newest == Some(rpc)))
    }

    /// agy was busy, and the newest goes again at `at`.
    pub fn away(&mut self, flight: Flight, at: i64) {
        self.away = Some((flight, at));
    }

    /// The prompt whose time to go again came: sent anew, it's [`Self::sent`] again under its new request's id.
    pub fn due(&mut self, now: i64) -> Option<Flight> {
        self.away.take_if(|(_, at)| *at <= now).map(|(f, _)| f)
    }

    pub fn next_due(&self) -> Option<i64> {
        self.away.as_ref().map(|(_, at)| *at)
    }

    /// The turn stops: what was to go again doesn't.
    pub fn stop(&mut self) -> Option<Flight> {
        self.away.take().map(|(f, _)| f)
    }

    /// Takes every prompt sent to agy that it hasn't answered, in send order.
    pub fn drain_open(&mut self) -> Vec<Flight> {
        self.newest = None;
        std::mem::take(&mut self.open)
    }

    /// The newest, where it isn't answered: it's with agy, or goes again.
    pub fn newest(&self) -> Option<&Flight> {
        let open = self.newest.and_then(|n| self.open.iter().find(|f| f.rpc == n));
        open.or(self.away.as_ref().map(|(f, _)| f))
    }

    pub fn is_open(&self) -> bool {
        self.newest().is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn flight(rpc: u64, message: &str) -> Flight {
        Flight { rpc, message: Some(message.into()), params: json!({"sessionId": "s1", "prompt": []}), watch: Watch::default() }
    }

    #[test]
    fn agy_t3code_a37_the_newest_prompts_answer_is_the_turns() {
        // ADAPTER:9282-9305, 9364: a steer supersedes the prompt before it.
        let mut f = Flights::default();
        assert!(!f.is_open());
        assert_eq!(f.sent(flight(3, "main")), None);
        assert_eq!(f.sent(flight(4, "steer")), None);
        assert_eq!(f.answered(3).map(|(f, newest)| (f.message, newest)), Some((Some("main".into()), false)));
        assert_eq!(f.newest().map(|f| f.rpc), Some(4));
        assert_eq!(f.answered(4).map(|(f, newest)| (f.message, newest)), Some((Some("steer".into()), true)));
        assert!(!f.is_open());
        assert_eq!(f.answered(4), None);
    }

    #[test]
    fn agy_t3code_a37_a_prompt_turned_away_goes_again_until_a_newer_one_goes() {
        // ADAPTER:195-215: rechecked before each resend.
        let mut f = Flights::default();
        f.sent(flight(3, "main"));
        let Some((busy, true)) = f.answered(3) else { return assert_eq!(f.answered(3), None, "the newest") };
        f.away(busy, 1_000);
        assert!(f.is_open() && f.next_due() == Some(1_000));
        assert_eq!(f.due(999), None);
        let again = f.due(1_000).map(|again| Flight { rpc: 4, ..again });
        assert_eq!(again.as_ref().map(|a| a.message.clone()), Some(Some("main".into())));
        assert_eq!(again.and_then(|a| f.sent(a)), None);
        assert_eq!(f.answered(4).map(|(_, newest)| newest), Some(true));
        // A newer one goes: it isn't sent again.
        f.sent(flight(5, "late"));
        let busy = f.answered(5).map(|(b, _)| b);
        assert_eq!(busy.map(|b| f.away(b, 2_000)), Some(()));
        assert_eq!(f.sent(flight(6, "steer")).and_then(|f| f.message), Some("late".into()));
        assert_eq!(f.due(i64::MAX), None);
        // Nor once the turn stops.
        let busy = f.answered(6).map(|(b, _)| b);
        assert_eq!(busy.map(|b| f.away(b, 3_000)), Some(()));
        assert_eq!(f.stop().and_then(|f| f.message), Some("steer".into()));
        assert_eq!((f.due(i64::MAX), f.is_open()), (None, false));

        // Draining open flights returns them in send order and clears newest/open.
        f.sent(flight(7, "first"));
        f.sent(flight(8, "second"));
        let drained: Vec<Option<String>> = f.drain_open().into_iter().map(|fl| fl.message).collect();
        assert_eq!(drained, [Some("first".into()), Some("second".into())]);
        assert!(!f.is_open() && f.answered(7).is_none() && f.answered(8).is_none());
    }
}
