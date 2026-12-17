//! Transmitter database for TII decoding: the admin's CSV file and the MagicDAB
//! list (the server map's answers for the codes heard, txremote.rs); where both
//! know a code, the one the settings prefer (the CSV by default).
//!
//! The format: columns separated by semicolons (id; country; channel; label; EId; TII; location;
//! latitude; longitude; altitude; height; polarization; frequency MHz; power kW).

use serde::Serialize;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Transmitter {
    pub country: String,
    pub channel: String,
    pub label: String,
    pub eid: u16,
    pub ecc: u8,
    pub main: u8,
    pub sub: u8,
    pub location: String,
    pub lat: f64,
    pub lon: f64,
    pub altitude: f64,
    pub height: f64,
    pub polarization: String,
    pub frequency: u32,
    pub power_kw: f32,
    /// Where it comes from: a source of the MagicDAB list (its attribution,
    /// txremote::Source); none for the admin's CSV.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub src: Option<String>,
    /// The site's page at its source (RadioPolska), opened from the TII view.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
}

/// A code found only on another channel names a transmitter at most this far
/// from the receiver (`TxDb::find`).
const MOVED_KM: f64 = 300.0;

#[derive(Default)]
pub struct TxDb {
    /// The admin's CSV.
    by_key: HashMap<(u16, u8, u8), Vec<Transmitter>>,
    /// The MagicDAB list (empty with it off).
    remote: HashMap<(u16, u8, u8), Vec<Transmitter>>,
    /// The MagicDAB list wins where both know a code.
    pub prefer_remote: bool,
    /// Transmitters of the CSV without a TII code, per EId: shown as not
    /// received on the TII map, never named for a code.
    codeless: HashMap<u16, Vec<Transmitter>>,
    pub count: usize,
    pub updated: Option<i64>,
}

/// ECC per ISO country code.
fn ecc_for_country(c: &str) -> u8 {
    match c {
        "AT" | "BE" | "DE" | "IT" | "MT" | "AL" | "HU" | "RU" | "AD" | "IL" | "DZ" | "EG" => 0xE0,
        "CH" | "DK" | "FR" | "GB" | "GI" | "GR" | "LU" | "FI" | "BG" | "RO" | "CY" | "SM" => 0xE1,
        "CZ" | "ES" | "MC" | "NO" | "PL" | "RS" | "SK" | "TN" | "VA" | "LT" | "IS" | "LI" | "MA" => 0xE2,
        "AZ" | "HR" | "IE" | "NL" | "SE" | "TR" | "ME" | "LV" | "BY" | "KZ" => 0xE3,
        "MK" | "SI" | "TM" | "UA" | "PT" | "EE" | "MD" | "BA" | "GE" | "AM" | "XK" => 0xE4,
        "AU" | "MY" => 0xF0,
        "IR" | "KR" | "OM" => 0xF1,
        "ID" | "KW" | "QA" => 0xF2,
        "TH" => 0xF3,
        "ZA" => 0xD0,
        _ => 0,
    }
}

impl TxDb {
    pub fn file(dir: &Path) -> PathBuf {
        dir.join("transmitters.csv")
    }

    pub fn load(dir: &Path) -> Self {
        let path = Self::file(dir);
        let mut db = TxDb::default();
        if let Ok(txt) = std::fs::read_to_string(&path) {
            db.parse(&txt);
            db.updated = std::fs::metadata(&path)
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_secs() as i64);
        }
        db
    }

    /// Parse CSV content; returns the number of transmitters.
    pub fn parse(&mut self, txt: &str) -> usize {
        self.by_key.clear();
        self.codeless.clear();
        self.count = 0;
        let txt = txt.trim_start_matches('\u{feff}');
        for (n, line) in txt.lines().enumerate() {
            if n == 0 && !line.chars().next().map(|c| c.is_ascii_digit()).unwrap_or(false) {
                // header line
                continue;
            }
            let cols: Vec<&str> = line.split(';').map(|c| c.trim()).collect();
            if cols.len() < 14 {
                continue;
            }
            let lat: f64 = cols[7].replace(',', ".").parse().unwrap_or(f64::NAN);
            let lon: f64 = cols[8].replace(',', ".").parse().unwrap_or(f64::NAN);
            if !lat.is_finite() || !lon.is_finite() || lat.abs() > 90.0 || lon.abs() > 180.0 {
                continue;
            }
            let Ok(eid) = u16::from_str_radix(cols[4].trim_start_matches("0x"), 16) else { continue };
            // (no code: a site of the multiplex all the same, for the TII map)
            let tii = cols[5].parse::<u16>().ok();
            let country = cols[1].to_uppercase();
            let tx = Transmitter {
                ecc: ecc_for_country(&country),
                country,
                channel: cols[2].to_string(),
                label: cols[3].to_string(),
                eid,
                main: tii.map_or(0, |t| (t / 100) as u8),
                sub: tii.map_or(0, |t| (t % 100) as u8),
                location: cols[6].to_string(),
                lat,
                lon,
                altitude: cols[9].replace(',', ".").parse().unwrap_or(0.0),
                height: cols[10].replace(',', ".").parse().unwrap_or(0.0),
                polarization: cols[11].to_string(),
                frequency: (cols[12].replace(',', ".").parse::<f64>().unwrap_or(0.0) * 1000.0).round() as u32,
                power_kw: cols[13].replace(',', ".").parse().unwrap_or(0.0),
                src: None,
                url: None,
            };
            if tii.is_none() {
                self.codeless.entry(tx.eid).or_default().push(tx);
                continue;
            }
            self.by_key.entry((tx.eid, tx.main, tx.sub)).or_default().push(tx);
            self.count += 1;
        }
        self.count
    }

    /// Look up a transmitter by ensemble id, ECC, TII code and frequency (kHz);
    /// of several with all that alike, the nearest to `near` (lat, lon): a
    /// network reuses its codes in another region, on the same frequency.
    /// A code the list has only on another channel: a multiplex that moved (the
    /// list behind), so only a transmitter within `MOVED_KM` of the receiver, as
    /// the server map does (dab-dx-aggregator txdb.js). Far away it is a misread
    /// code (two transmitters mixed, the distorted TII of a strong one), not
    /// that transmitter: one 572 km off on the other channel got the place before.
    pub fn find(&self, eid: u16, ecc: Option<u8>, main: u8, sub: u8, freq_khz: u32, near: Option<(f64, f64)>) -> Option<&Transmitter> {
        let list = self.list(&(eid, main, sub))?;
        let dist = |t: &Transmitter| near.map(|(lat, lon)| distance_azimuth(lat, lon, t.lat, t.lon).0);
        // (a few kHz either way: lists give MHz with three decimals)
        let on = |t: &&Transmitter| freq_khz == 0 || t.frequency == 0 || t.frequency.abs_diff(freq_khz) <= 8;
        let key = |t: &&Transmitter| {
            let ecc_penalty = match ecc {
                Some(e) if t.ecc != 0 && t.ecc != e => 1_000_000i64,
                _ => 0,
            };
            (ecc_penalty, dist(t).map_or(0, |d| (d * 1000.0) as i64))
        };
        // prefer a matching ECC, then the nearest
        if let Some(t) = list.iter().filter(on).min_by_key(key) {
            return Some(t);
        }
        near?;
        list.iter().filter(|t| dist(t).is_some_and(|d| d <= MOVED_KM)).min_by_key(key)
    }

    /// `find`, and for a code the lists do not have under `eid`, the
    /// transmitter of another multiplex on the same channel (`others`: those
    /// heard on it here): with two multiplexes on a channel the codes of both
    /// come with the one decoded. Only when exactly one of `others` has the
    /// code and `eid` has no transmitter of its main ID (a site its own list
    /// lacks is not taken for another multiplex's).
    #[allow(clippy::too_many_arguments)]
    pub fn find_on_channel(
        &self,
        eid: u16,
        others: &[u16],
        ecc: Option<u8>,
        main: u8,
        sub: u8,
        freq_khz: u32,
        near: Option<(f64, f64)>,
    ) -> Option<&Transmitter> {
        if let Some(t) = self.find(eid, ecc, main, sub, freq_khz, near) {
            return Some(t);
        }
        if self.all().any(|((e, m, _), _)| *e == eid && *m == main) {
            return None;
        }
        let mut tried: Vec<u16> = Vec::new();
        let mut found = None;
        for &o in others {
            if o == eid || tried.contains(&o) {
                continue;
            }
            tried.push(o);
            if let Some(t) = self.find(o, ecc, main, sub, freq_khz, near) {
                if found.is_some() {
                    return None;
                }
                found = Some(t);
            }
        }
        found
    }

    /// The admin's CSV gone (Settings > TII, the bin): the MagicDAB list stays.
    pub fn clear_csv(&mut self) {
        self.by_key.clear();
        self.codeless.clear();
        self.count = 0;
        self.updated = None;
    }

    /// The MagicDAB list as the map answered so far (txremote.rs); empty with it off.
    pub fn set_remote(&mut self, remote: HashMap<(u16, u8, u8), Vec<Transmitter>>) {
        self.remote = remote;
    }

    /// Codes the MagicDAB list names.
    pub fn remote_count(&self) -> usize {
        self.remote.len()
    }

    /// The transmitters of a code: of the preferred list, else of the other.
    fn list(&self, key: &(u16, u8, u8)) -> Option<&Vec<Transmitter>> {
        let (first, second) = if self.prefer_remote { (&self.remote, &self.by_key) } else { (&self.by_key, &self.remote) };
        first.get(key).or_else(|| second.get(key))
    }

    /// Every code of both lists once, with the transmitters `list` gives it.
    fn all(&self) -> impl Iterator<Item = (&(u16, u8, u8), &Vec<Transmitter>)> {
        let (first, second) = if self.prefer_remote { (&self.remote, &self.by_key) } else { (&self.by_key, &self.remote) };
        first.iter().chain(second.iter().filter(move |(k, _)| !first.contains_key(*k)))
    }

    /// The transmitters within `km` of `lat`, `lon`.
    pub fn within(&self, lat: f64, lon: f64, km: f64) -> Vec<&Transmitter> {
        self.all().flat_map(|(_, v)| v.iter()).filter(|t| distance_azimuth(lat, lon, t.lat, t.lon).0 <= km).collect()
    }

    /// The CSV's transmitters of an ensemble without a TII code.
    pub fn codeless(&self, eid: u16) -> &[Transmitter] {
        self.codeless.get(&eid).map_or(&[], |v| v.as_slice())
    }

    /// All transmitters of an ensemble (for showing undetected ones on the map).
    pub fn ensemble(&self, eid: u16) -> Vec<&Transmitter> {
        self.all().filter(|((e, _, _), _)| *e == eid).flat_map(|(_, v)| v.iter()).collect()
    }

    /// How far (km) from `lat`, `lon` the ensemble on `freq_khz` comes: its
    /// nearest transmitter heard (`heard`: TII codes), else its nearest one
    /// known on that frequency (every one is at least that far); with the
    /// code of the transmitter heard.
    pub fn reception_km(
        &self,
        eid: u16,
        ecc: Option<u8>,
        freq_khz: u32,
        heard: &[(u8, u8)],
        lat: f64,
        lon: f64,
    ) -> Option<(f64, Option<(u8, u8)>)> {
        let km = |t: &Transmitter| distance_azimuth(lat, lon, t.lat, t.lon).0;
        let nearest = |a: &(f64, Option<(u8, u8)>), b: &(f64, Option<(u8, u8)>)| a.0.total_cmp(&b.0);
        let tx = heard
            .iter()
            .filter_map(|&(m, s)| self.find(eid, ecc, m, s, freq_khz, Some((lat, lon))).map(|t| (km(t), Some((m, s)))))
            .min_by(nearest);
        tx.or_else(|| {
            self.ensemble(eid)
                .into_iter()
                .filter(|t| t.frequency.abs_diff(freq_khz) <= 50 && ecc.is_none_or(|e| t.ecc == 0 || t.ecc == e))
                .map(|t| (km(t), None))
                .min_by(nearest)
        })
    }
}

/// Great circle distance (km) and initial bearing (degrees) between two points.
pub fn distance_azimuth(lat1: f64, lon1: f64, lat2: f64, lon2: f64) -> (f64, f64) {
    let (p1, p2) = (lat1.to_radians(), lat2.to_radians());
    let dl = (lon2 - lon1).to_radians();
    let dp = p2 - p1;
    let a = (dp / 2.0).sin().powi(2) + p1.cos() * p2.cos() * (dl / 2.0).sin().powi(2);
    let d = 2.0 * 6371.0 * a.sqrt().atan2((1.0 - a).sqrt());
    let y = dl.sin() * p2.cos();
    let x = p1.cos() * p2.sin() - p1.sin() * p2.cos() * dl.cos();
    let az = (y.atan2(x).to_degrees() + 360.0) % 360.0;
    (d, az)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_transmitter_without_a_code_is_a_site_of_its_multiplex_only() {
        let mut db = TxDb::default();
        let n = db.parse(
            "id;country;channel;label;eid;tii;location;lat;lon;alt;height;pol;freq;power\n\
             1;PL;5B;Example Mux;3A5D;;Northfield/Hill Tower;49.9;19.2;1000;50;v;176.640;1\n\
             2;PL;5B;Example Mux;3A5D;none;Southfield/Mill Street;50.2;18.8;0;0;v;176.640;1\n",
        );
        assert_eq!(n, 0, "no code: not counted");
        assert_eq!(db.codeless(0x3A5D).len(), 2);
        assert!(db.ensemble(0x3A5D).is_empty());
        assert!(db.find(0x3A5D, Some(0xE2), 0, 0, 176640, None).is_none());
    }

    #[test]
    fn the_preferred_list_wins_where_both_know_a_code() {
        let mut db = TxDb::default();
        db.parse(
            "id;country;channel;label;eid;tii;location;lat;lon;alt;height;pol;freq;power\n\
             1;PL;11B;Example Mux;3C9A;807;CSV Eastbrook;51.5;18.5;0;0;v;218.640;10\n",
        );
        let remote = |code: (u8, u8), name: &str| Transmitter {
            country: "PL".into(),
            channel: "11B".into(),
            label: "Example Mux".into(),
            eid: 0x3C9A,
            ecc: 0xE2,
            main: code.0,
            sub: code.1,
            location: name.into(),
            lat: 52.07,
            lon: 17.57,
            altitude: 0.0,
            height: 0.0,
            polarization: "v".into(),
            frequency: 218640,
            power_kw: 10.0,
            src: Some("radiopolska".into()),
            url: None,
        };
        let mut list = HashMap::new();
        list.insert((0x3C9A, 8, 7), vec![remote((8, 7), "Eastbrook/Water Tower")]);
        list.insert((0x3C9A, 8, 5), vec![remote((8, 5), "Westmoor/Radio Mast")]);
        db.set_remote(list);
        let name = |db: &TxDb, m, s| db.find(0x3C9A, Some(0xE2), m, s, 218640, None).map(|t| t.location.clone());
        // the CSV by default; a code only the MagicDAB list knows from there
        assert_eq!(name(&db, 8, 7).as_deref(), Some("CSV Eastbrook"));
        assert_eq!(name(&db, 8, 5).as_deref(), Some("Westmoor/Radio Mast"));
        assert_eq!(db.ensemble(0x3C9A).len(), 2);
        db.prefer_remote = true;
        assert_eq!(name(&db, 8, 7).as_deref(), Some("Eastbrook/Water Tower"));
        assert_eq!(db.find(0x3C9A, Some(0xE2), 8, 7, 0, None).and_then(|t| t.src.clone()).as_deref(), Some("radiopolska"));
        // the MagicDAB list off: the CSV alone
        db.set_remote(HashMap::new());
        assert_eq!(name(&db, 8, 5), None);
        assert_eq!(db.remote_count(), 0);
    }

    #[test]
    fn a_multiplex_is_as_far_as_its_nearest_transmitter_heard_else_known() {
        let mut db = TxDb::default();
        db.parse(
            "id;country;channel;label;eid;tii;location;lat;lon;alt;height;pol;freq;power\n\
             1;PL;10D;MUX;3A01;101;Near;50.0;19.0;0;0;H;215.072;10\n\
             2;PL;10D;MUX;3A01;102;Far;52.5;19.0;0;0;H;215.072;10\n\
             3;PL;5A;MUX;3A01;103;Other channel;50.1;19.0;0;0;H;174.928;10\n",
        );
        let at = |heard: &[(u8, u8)], f: u32| db.reception_km(0x3A01, Some(0xE2), f, heard, 50.0, 19.0).map(|(d, c)| (d.round(), c));
        // the far one heard alone, both heard, none heard (the nearest known on 10D)
        assert_eq!(at(&[(1, 2)], 215072), Some((278.0, Some((1, 2)))));
        assert_eq!(at(&[(1, 2), (1, 1)], 215072), Some((0.0, Some((1, 1)))));
        assert_eq!(at(&[], 215072), Some((0.0, None)));
        assert_eq!(at(&[], 174928).map(|x| x.0), Some(11.0));
        assert_eq!(at(&[], 227360), None);
    }

    /// One code on one frequency in two regions (a national network): the
    /// transmitter near the receiver, not the first in the list.
    #[test]
    fn of_two_transmitters_with_one_code_the_nearer_one() {
        let mut db = TxDb::default();
        db.parse(
            "id;country;channel;label;eid;tii;location;lat;lon;alt;height;pol;freq;power\n\
             1;PL;8B;MUX;3A02;1002;Far away;49.2;19.6;0;0;V;197.648;5\n\
             2;PL;8B;MUX;3A02;1002;Here;50.0;19.0;0;0;V;197.648;5\n",
        );
        let find = |near| db.find(0x3A02, Some(0xE2), 10, 2, 197648, near).map(|t| t.location.clone());
        assert_eq!(find(Some((50.01, 19.0))).as_deref(), Some("Here"));
        assert_eq!(find(Some((49.25, 19.6))).as_deref(), Some("Far away"));
        // (no position of the receiver: one of them)
        assert!(find(None).is_some());
    }

    /// A code the list has only on another channel gets no transmitter (a
    /// misread code got a place 500 km away on another channel before).
    #[test]
    fn a_code_only_on_another_channel_is_no_transmitter() {
        let mut db = TxDb::default();
        db.parse(
            "id;country;channel;label;eid;tii;location;lat;lon;alt;height;pol;freq;power\n\
             1;PL;8A;MUX;3A02;1808;Other channel;49.2;19.6;0;0;V;195.936;5\n\
             2;PL;8B;MUX;3A02;0908;Here;50.0;19.0;0;0;V;197.648;5\n",
        );
        // (no position of the receiver: nothing on another channel)
        assert!(db.find(0x3A02, Some(0xE2), 18, 8, 197648, None).is_none());
        assert_eq!(db.find(0x3A02, Some(0xE2), 9, 8, 197648, None).map(|t| t.location.as_str()), Some("Here"));
        // far away on another channel: a misread code; nearby: a multiplex that moved
        assert!(db.find(0x3A02, Some(0xE2), 18, 8, 197648, Some((54.5, 18.6))).is_none());
        assert!(db.find(0x3A02, Some(0xE2), 18, 8, 197648, Some((50.0, 19.0))).is_some());
        // (the frequency not known, e.g. an ETI stream: as before)
        assert!(db.find(0x3A02, Some(0xE2), 18, 8, 0, None).is_some());
    }

    /// Two multiplexes on a channel: a code the decoded one has not, the other
    /// one heard there has, is that one's transmitter; not when the decoded
    /// one uses the code's main ID itself, nor when two others have the code.
    #[test]
    fn a_code_of_the_other_multiplex_on_the_channel_is_its_transmitter() {
        let mut db = TxDb::default();
        db.parse(
            "id;country;channel;label;eid;tii;location;lat;lon;alt;height;pol;freq;power\n\
             1;PL;11A;Mux A;3A10;1301;East Hill;50.0;21.4;0;0;V;216.928;10\n\
             2;PL;11A;Mux B;3A20;0404;West Hill;50.4;19.5;0;0;V;216.928;10\n\
             3;PL;11A;Mux B;3A20;1302;West Tower;50.3;19.4;0;0;V;216.928;10\n\
             4;PL;11A;Mux C;3A30;0505;Hill C;51.0;20.0;0;0;V;216.928;10\n\
             5;PL;11A;Mux D;3A40;0505;South Hill;49.5;20.0;0;0;V;216.928;10\n",
        );
        let at =
            |others: &[u16], main, sub| db.find_on_channel(0x3A10, others, Some(0xE2), main, sub, 216928, None).map(|t| t.location.clone());
        // its own code; another multiplex's code only with that one heard on the channel
        assert_eq!(at(&[], 13, 1).as_deref(), Some("East Hill"));
        assert_eq!(at(&[], 4, 4), None);
        assert_eq!(at(&[0x3A20], 4, 4).as_deref(), Some("West Hill"));
        // main ID 13 is its own: 13-2 stays unknown, not the other multiplex's
        assert_eq!(at(&[0x3A20], 13, 2), None);
        // two others with the code: neither
        assert_eq!(at(&[0x3A30, 0x3A40], 5, 5), None);
        assert_eq!(at(&[0x3A30], 5, 5).as_deref(), Some("Hill C"));
    }
}
