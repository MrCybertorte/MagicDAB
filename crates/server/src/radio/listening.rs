//! How many listen to each station, for every listener (Settings > Access,
//! "Show listeners at the stations", on by default): the clients with the
//! sound on, counted per station of their receiver, sent to the clients of
//! that receiver when the counts change (at most every 2 s) and to a client
//! that has not had them yet. Counts only, no one named; the interface shows
//! a count only when someone besides the listener listens.

use super::*;
use std::collections::BTreeMap;

const EVERY: Duration = Duration::from_secs(2);

#[derive(Default)]
pub struct State {
    last: Option<Instant>,
    /// The message each receiver's clients got last (slot -> message).
    sent: HashMap<u32, Value>,
    /// Clients that got the counts of their receiver.
    told: HashSet<u64>,
}

/// The message of one receiver's counts: [[SId, count], ...].
fn message(counts: Option<&BTreeMap<u32, usize>>) -> Value {
    let list: Vec<[u64; 2]> = counts.into_iter().flatten().map(|(&sid, &n)| [sid as u64, n as u64]).collect();
    json!({"type": "stationListeners", "counts": list})
}

impl Radio {
    pub(super) fn listening_tick(&mut self) {
        if self.listening.last.is_some_and(|t| t.elapsed() < EVERY) {
            return;
        }
        self.listening.last = Some(Instant::now());
        // (switched off: no counts, the ones shown go once)
        let counts = if self.settings.access.show_station_listeners { self.hub.station_counts() } else { HashMap::new() };
        let ids = self.hub.ids();
        self.listening.told.retain(|id| ids.contains(id));
        let mut slots: HashSet<u32> = self.listening.sent.keys().copied().collect();
        slots.extend(counts.keys().copied());
        for slot in slots {
            let msg = message(counts.get(&slot));
            if self.listening.sent.get(&slot) == Some(&msg) {
                continue;
            }
            self.hub.broadcast(text(&msg), |c| c.slot == slot);
            for id in self.hub.ids() {
                if self.hub.update(id, |c| c.slot == slot).unwrap_or(false) {
                    self.listening.told.insert(id);
                }
            }
            if counts.contains_key(&slot) {
                self.listening.sent.insert(slot, msg);
            } else {
                self.listening.sent.remove(&slot);
            }
        }
        // (a new client, or one on another receiver now: what its receiver has)
        for id in ids {
            if self.listening.told.contains(&id) {
                continue;
            }
            let Some(slot) = self.hub.update(id, |c| c.slot) else { continue };
            self.hub.send(id, text(&message(counts.get(&slot))));
            self.listening.told.insert(id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_counts_of_a_receiver_as_pairs_of_sid_and_count() {
        let mut m = BTreeMap::new();
        m.insert(0x3201, 2);
        m.insert(0x3203, 1);
        let v = message(Some(&m));
        assert_eq!(v["type"], "stationListeners");
        assert_eq!(v["counts"], json!([[0x3201, 2], [0x3203, 1]]));
        let none = message(None);
        assert_eq!(none["counts"], json!([]));
    }
}
