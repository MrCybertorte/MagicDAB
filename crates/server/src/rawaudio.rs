//! The stations' audio as broadcast for the API's `/services/{sid}/raw`: the
//! access units of DAB+ in LOAS/LATM frames (playable by ffmpeg and VLC), the
//! frames of DAB in MPEG Layer II. Nothing is decoded or encoded again for it:
//! only stations a receiver decodes anyway (listened to, streamed, or every one
//! with Monitoring) are passed on, so it costs neither decoders nor the
//! streams' "max" (icy.rs).
//!
//! One ring of frames per station, shared by its listeners (the memory is the
//! stations', not the connections'); a listener that falls behind the ring is
//! cut off. Each listener holds a place (`Slot`) until its response ends, also
//! one that stopped reading: places are counted for the receiver and for each
//! address.

use parking_lot::Mutex;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, LazyLock};
use tokio::sync::broadcast;

/// Frames of a station kept for its listeners: about 5 to 15 s of DAB+ (an
/// access unit is 20 to 60 ms).
const QUEUE: usize = 256;
/// Raw listeners of the whole receiver at most, and of one address (a
/// monitoring program takes every station of every multiplex).
pub const MAX: usize = 300;
pub const PER_ADDRESS: usize = 150;

pub struct Frame {
    pub data: Vec<u8>,
    /// LOAS/LATM AAC (DAB+); otherwise MPEG Layer II (DAB).
    pub aac: bool,
}

#[derive(Debug, PartialEq)]
pub enum Refused {
    Full,
    Address,
}

#[derive(Default)]
pub struct RawTaps {
    /// (channel in capitals, SId) -> its frames
    subs: Mutex<HashMap<(String, u32), broadcast::Sender<Arc<Frame>>>>,
    /// listeners by address
    places: Mutex<HashMap<String, usize>>,
    /// the stations with listeners at the last `take_changed`
    last: Mutex<HashSet<(String, u32)>>,
    /// the main receiver's multiplex: where a call without `?channel=` goes
    main: Mutex<Option<String>>,
}

pub static RAW: LazyLock<RawTaps> = LazyLock::new(RawTaps::default);

/// A listener's place, given back when its response ends.
pub struct Slot {
    taps: &'static RawTaps,
    address: String,
}

impl Drop for Slot {
    fn drop(&mut self) {
        let mut p = self.taps.places.lock();
        if let Some(n) = p.get_mut(&self.address) {
            *n -= 1;
            if *n == 0 {
                p.remove(&self.address);
            }
        }
    }
}

impl RawTaps {
    /// A listener of a station of a multiplex, from `address`.
    pub fn subscribe(&'static self, channel: &str, sid: u32, address: &str) -> Result<(broadcast::Receiver<Arc<Frame>>, Slot), Refused> {
        {
            let mut p = self.places.lock();
            if p.values().sum::<usize>() >= MAX {
                return Err(Refused::Full);
            }
            let n = p.entry(address.to_string()).or_default();
            if *n >= PER_ADDRESS {
                return Err(Refused::Address);
            }
            *n += 1;
        }
        let slot = Slot { taps: self, address: address.to_string() };
        let mut subs = self.subs.lock();
        let tx = subs.entry((channel.to_ascii_uppercase(), sid)).or_insert_with(|| broadcast::channel(QUEUE).0);
        Ok((tx.subscribe(), slot))
    }

    /// The radio thread, every tick: true when the stations listened to
    /// changed (their encoded audio is passed on, see device.rs and slots.rs).
    pub fn take_changed(&self) -> bool {
        let mut subs = self.subs.lock();
        subs.retain(|_, tx| tx.receiver_count() > 0);
        let now: HashSet<(String, u32)> = subs.keys().cloned().collect();
        let mut last = self.last.lock();
        let changed = *last != now;
        *last = now;
        changed
    }

    /// The stations of a multiplex somebody takes raw.
    pub fn wanted(&self, channel: &str) -> Vec<u32> {
        self.subs
            .lock()
            .iter()
            .filter(|((c, _), tx)| c.eq_ignore_ascii_case(channel) && tx.receiver_count() > 0)
            .map(|((_, sid), _)| *sid)
            .collect()
    }

    pub fn set_main(&self, channel: Option<&str>) {
        let mut m = self.main.lock();
        if m.as_deref() != channel {
            *m = channel.map(str::to_ascii_uppercase);
        }
    }

    pub fn main(&self) -> Option<String> {
        self.main.lock().clone()
    }

    /// A frame of a station, once for all its listeners.
    pub fn send(&self, channel: &str, sid: u32, data: &[u8], aac: bool) {
        let subs = self.subs.lock();
        if subs.is_empty() {
            return;
        }
        if let Some(tx) = subs.get(&(channel.to_ascii_uppercase(), sid)) {
            let _ = tx.send(Arc::new(Frame { data: data.to_vec(), aac }));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn taps() -> &'static RawTaps {
        Box::leak(Box::new(RawTaps::default()))
    }

    #[test]
    fn frames_reach_the_listeners_of_their_station_only() {
        let t = taps();
        let (mut a, _sa) = t.subscribe("5a", 0x3B0D, "192.0.2.1").unwrap();
        let (mut b, _sb) = t.subscribe("5A", 0x3A09, "192.0.2.1").unwrap();
        assert!(t.take_changed());
        assert_eq!(t.wanted("5A").len(), 2);
        t.send("5A", 0x3B0D, &[1, 2, 3], true);
        assert_eq!(a.try_recv().unwrap().data, vec![1, 2, 3]);
        assert!(b.try_recv().is_err());
        drop(a);
        assert!(t.take_changed());
        assert_eq!(t.wanted("5A"), vec![0x3A09]);
        assert!(!t.take_changed());
    }

    #[test]
    fn places_are_counted_per_address_and_given_back() {
        let t = taps();
        let mut held = Vec::new();
        for _ in 0..PER_ADDRESS {
            held.push(t.subscribe("5A", 1, "192.0.2.9").unwrap());
        }
        assert_eq!(t.subscribe("5A", 1, "192.0.2.9").err(), Some(Refused::Address));
        // (one that stopped reading keeps its place until its response ends)
        held.pop();
        assert!(t.subscribe("5A", 1, "192.0.2.9").is_ok());
        // a listener that falls behind the ring is told so (the stream ends)
        let (mut slow, _s) = t.subscribe("5A", 2, "192.0.2.10").unwrap();
        for i in 0..QUEUE + 10 {
            t.send("5A", 2, &[i as u8], true);
        }
        assert!(matches!(slow.try_recv(), Err(broadcast::error::TryRecvError::Lagged(_))));
    }
}
