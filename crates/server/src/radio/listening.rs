//! How many listen to each station, for every listener (Settings > Access,
//! "Show listeners at the stations", on by default): the clients with the
//! sound on, counted per station of their receiver. Each client gets the
//! counts of its receiver together with the station it is counted for itself
//! (`own`), read at the same moment, when they change (at most every 2 s):
//! between two counts the interface moves its own listener to the station it
//! listens to now. Counts only, no one named.

use super::*;
use std::collections::BTreeMap;

const EVERY: Duration = Duration::from_secs(2);

#[derive(Default)]
pub struct State {
    last: Option<Instant>,
    /// The message each client got last.
    sent: HashMap<u64, Value>,
}

/// The message of one receiver's counts, [[SId, count], ...], the station the
/// client itself is counted for, and whether the counts are shown at all.
fn message(counts: Option<&BTreeMap<u32, usize>>, own: Option<u32>, on: bool) -> Value {
    let list: Vec<[u64; 2]> = counts.into_iter().flatten().map(|(&sid, &n)| [sid as u64, n as u64]).collect();
    json!({"type": "stationListeners", "counts": list, "own": own, "on": on})
}

/// Receiver -> SId -> count, of (client, receiver, station counted for).
fn counts(all: &[(u64, u32, Option<u32>)]) -> HashMap<u32, BTreeMap<u32, usize>> {
    let mut out: HashMap<u32, BTreeMap<u32, usize>> = HashMap::new();
    for (_, slot, own) in all {
        if let Some(sid) = own {
            *out.entry(*slot).or_default().entry(*sid).or_default() += 1;
        }
    }
    out
}

impl Radio {
    pub(super) fn listening_tick(&mut self) {
        if self.listening.last.is_some_and(|t| t.elapsed() < EVERY) {
            return;
        }
        self.listening.last = Some(Instant::now());
        let all = self.hub.listening();
        // (switched off: no counts, the ones shown go once)
        let show = self.settings.access.show_station_listeners;
        let counts = if show { counts(&all) } else { HashMap::new() };
        self.listening.sent.retain(|id, _| all.iter().any(|(i, ..)| i == id));
        for (id, slot, own) in all {
            let msg = message(counts.get(&slot), own.filter(|_| show), show);
            if self.listening.sent.get(&id) == Some(&msg) {
                continue;
            }
            self.hub.send(id, text(&msg));
            self.listening.sent.insert(id, msg);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_counts_of_a_receiver_and_the_clients_own_station() {
        // (two on one station and one on another of receiver 0, one on receiver 1, one silent)
        let all = [(1, 0, Some(0x3201)), (2, 0, Some(0x3201)), (3, 0, Some(0x3203)), (4, 1, Some(0x3201)), (5, 0, None)];
        let c = counts(&all);
        let v = message(c.get(&0), Some(0x3203), true);
        assert_eq!(v["type"], "stationListeners");
        assert_eq!(v["counts"], json!([[0x3201, 2], [0x3203, 1]]));
        assert_eq!(v["own"], 0x3203);
        assert_eq!(v["on"], true);
        assert_eq!(message(c.get(&1), None, true)["counts"], json!([[0x3201, 1]]));
        let off = message(None, None, false);
        assert_eq!(off["counts"], json!([]));
        assert!(off["own"].is_null());
        assert_eq!(off["on"], false);
    }
}
