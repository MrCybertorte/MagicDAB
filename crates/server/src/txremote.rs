//! The MagicDAB list of transmitters (Settings > TII, "MagicDAB list"; on by
//! default on new installations): the transmitters of the TII codes heard,
//! asked of the server map's lookup (`POST /api/v1/txdb/lookup`) on a thread
//! of its own, with the sources of the data and their attribution
//! (`GET /api/v1/txdb/sources`). What goes out: the multiplex (ECC and EId),
//! the codes heard on it and this installation's id (the map can refuse an
//! installation that misuses it); no position. The answers stay on the disk
//! (data/txdb-remote.json): a code is asked again after 7 days, one the map
//! does not know after a day, and without the internet those of before serve.
//! The sources (asked daily) carry a version of the map's answers: when it
//! changes, every code heard is asked again at once instead of in 7 days.

use crate::servicelist::now;
use crate::txdb::Transmitter;
use crossbeam_channel::{Receiver, RecvTimeoutError, Sender};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

const DAY: i64 = 86400;
/// A transmitter of the answer is asked again after this long, a code the
/// map did not know after `MISS`; what was not heard for `KEEP` goes.
const FRESH: i64 = 7 * DAY;
const MISS: i64 = DAY;
const KEEP: i64 = 60 * DAY;
/// The sources (attribution) are asked again after a day.
const SOURCES_FRESH: i64 = DAY;
/// The answers' shape the cache holds: a cache of an older one is asked anew (2: the sites'
/// pages at their source, `url`; 16.12 a cache from 12.12 kept RadioPolska sites without
/// links for its 7 days).
const CACHE_VERSION: u32 = 2;
/// The map answers at most this much in one request.
const MAX_ENSEMBLES: usize = 16;
const MAX_CODES: usize = 24;
/// Codes kept at most (the oldest go first).
const MAX_ENTRIES: usize = 5000;
const TIMEOUT: Duration = Duration::from_secs(10);
/// After a failed request the next one in a minute, doubling up to half an hour.
const RETRY: Duration = Duration::from_secs(60);
const RETRY_MAX: Duration = Duration::from_secs(1800);
/// Codes heard close together go in one request.
const GATHER: Duration = Duration::from_secs(2);

/// A source of the map's data, as its attribution is shown.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default, rename_all = "camelCase")]
pub struct Source {
    pub id: String,
    pub name: String,
    pub licence: String,
    pub licence_url: String,
    pub url: String,
    pub attribution: String,
}

/// A transmitter of an answer.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default, rename_all = "camelCase")]
struct RemoteTx {
    site: String,
    country: String,
    block: String,
    label: String,
    lat: f64,
    lon: f64,
    alt: Option<f64>,
    height: Option<f64>,
    pol: Option<String>,
    freq_khz: Option<u32>,
    erp_kw: Option<f32>,
    src: String,
    /// The site's page at the source (https only).
    url: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct Entry {
    at: i64,
    /// Empty: the map does not know the code.
    txs: Vec<RemoteTx>,
}

#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
struct Cache {
    version: u32,
    /// "E2|3C9A|8|5" (ECC, EId, main, sub)
    codes: BTreeMap<String, Entry>,
    sources: Vec<Source>,
    sources_at: i64,
    /// The version of the map's answers at the last asking of the sources (empty: not known).
    map_version: String,
}

#[derive(Default)]
struct Shared {
    cache: Cache,
    /// The codes to ask for, per multiplex (ECC, EId).
    want: BTreeMap<(u8, u16), BTreeSet<(u8, u8)>>,
    since: Option<Instant>,
    map: String,
    /// The installation is on the map (its id goes with the questions).
    listed: bool,
    changed: bool,
    /// The sources changed (attribution): the pages get them anew.
    sources_changed: bool,
}

fn key(ecc: u8, eid: u16, code: (u8, u8)) -> String {
    format!("{ecc:02X}|{eid:04X}|{}|{}", code.0, code.1)
}

fn unkey(k: &str) -> Option<(u8, u16, u8, u8)> {
    let mut p = k.split('|');
    Some((
        u8::from_str_radix(p.next()?, 16).ok()?,
        u16::from_str_radix(p.next()?, 16).ok()?,
        p.next()?.parse().ok()?,
        p.next()?.parse().ok()?,
    ))
}

fn file(dir: &Path) -> PathBuf {
    dir.join("txdb-remote.json")
}

/// Every code is asked anew when next heard, its transmitters shown until then.
fn mark_stale(cache: &mut Cache, t: i64) {
    for e in cache.codes.values_mut() {
        e.at = e.at.min(t - FRESH);
    }
}

/// A cache of an older answer shape: every code is asked anew.
fn stale_if_old(cache: &mut Cache, t: i64) {
    if cache.version >= CACHE_VERSION {
        return;
    }
    mark_stale(cache, t);
    cache.version = CACHE_VERSION;
}

/// The version of the map's answers from its sources: another one than before means the
/// map's transmitters changed, so every code is asked anew (true). A map without versions
/// (None) changes nothing; the first version known is only kept.
fn take_map_version(cache: &mut Cache, version: Option<String>, t: i64) -> bool {
    let Some(v) = version.filter(|v| !v.is_empty()) else { return false };
    let changed = !cache.map_version.is_empty() && cache.map_version != v;
    if changed {
        mark_stale(cache, t);
    }
    cache.map_version = v;
    changed
}

fn fresh(e: &Entry, t: i64) -> bool {
    t - e.at < if e.txs.is_empty() { MISS } else { FRESH }
}

pub struct Remote {
    shared: Arc<Mutex<Shared>>,
    wake: Sender<()>,
}

impl Remote {
    pub fn start(dir: &Path) -> Remote {
        let mut cache: Cache = std::fs::read_to_string(file(dir)).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default();
        let t = now();
        cache.codes.retain(|_, e| t - e.at <= KEEP);
        stale_if_old(&mut cache, t);
        let shared = Arc::new(Mutex::new(Shared { cache, ..Default::default() }));
        let (wake, woken) = crossbeam_channel::bounded(1);
        let install = crate::servermap::Identity::load(dir).uuid;
        let worker = Worker { shared: shared.clone(), dir: dir.to_path_buf(), install, failures: 0, next_try: None };
        if let Err(e) = std::thread::Builder::new().name("txdb-remote".into()).spawn(move || worker.run(woken)) {
            log::warn!("MagicDAB list: cannot start: {e}");
        }
        Remote { shared, wake }
    }

    /// The codes heard on a multiplex: the map `map` is asked for those
    /// without a fresh answer (with the sources, once a day).
    /// `listed`: the installation is on the map, so its id goes with the
    /// question (the map can refuse one that misuses it); otherwise nothing
    /// says who asks.
    pub fn want(&self, map: &str, listed: bool, ecc: u8, eid: u16, codes: &[(u8, u8)]) {
        let t = now();
        let mut wake = false;
        {
            let mut g = self.shared.lock();
            g.map = map.trim_end_matches('/').to_string();
            g.listed = listed;
            for &c in codes {
                if g.cache.codes.get(&key(ecc, eid, c)).is_some_and(|e| fresh(e, t)) {
                    continue;
                }
                if g.want.entry((ecc, eid)).or_default().insert(c) {
                    g.since.get_or_insert_with(Instant::now);
                    wake = true;
                }
            }
            if t - g.cache.sources_at >= SOURCES_FRESH {
                wake = true;
            }
        }
        if wake {
            let _ = self.wake.try_send(());
        }
    }

    /// New answers since the last call (the TII views to redo).
    pub fn take_changed(&self) -> bool {
        std::mem::take(&mut self.shared.lock().changed)
    }

    /// The sources changed since the last call (the pages' hello anew).
    pub fn take_sources_changed(&self) -> bool {
        std::mem::take(&mut self.shared.lock().sources_changed)
    }

    /// The transmitters known so far, keyed as the CSV's (EId, main, sub).
    pub fn transmitters(&self) -> HashMap<(u16, u8, u8), Vec<Transmitter>> {
        let g = self.shared.lock();
        let mut out: HashMap<(u16, u8, u8), Vec<Transmitter>> = HashMap::new();
        for (k, e) in &g.cache.codes {
            let Some((ecc, eid, main, sub)) = unkey(k) else { continue };
            for r in &e.txs {
                out.entry((eid, main, sub)).or_default().push(Transmitter {
                    country: r.country.clone(),
                    channel: r.block.clone(),
                    label: r.label.clone(),
                    eid,
                    ecc,
                    main,
                    sub,
                    location: r.site.clone(),
                    lat: r.lat,
                    lon: r.lon,
                    altitude: r.alt.unwrap_or(0.0),
                    height: r.height.unwrap_or(0.0),
                    polarization: r.pol.clone().unwrap_or_default(),
                    frequency: r.freq_khz.unwrap_or(0),
                    power_kw: r.erp_kw.unwrap_or(0.0),
                    src: Some(r.src.clone()),
                    url: r.url.clone().filter(|u| {
                        u.starts_with("https://") && !u.chars().any(|c| c.is_whitespace() || matches!(c, '"' | '\'' | '<' | '>'))
                    }),
                });
            }
        }
        out
    }

    /// The sources of the map's data (attribution in the settings and on the map).
    pub fn sources(&self) -> Vec<Source> {
        self.shared.lock().cache.sources.clone()
    }
}

struct Worker {
    shared: Arc<Mutex<Shared>>,
    dir: PathBuf,
    install: String,
    failures: u32,
    next_try: Option<Instant>,
}

impl Worker {
    fn run(mut self, woken: Receiver<()>) {
        loop {
            let wait = self.step();
            if let Err(RecvTimeoutError::Disconnected) = woken.recv_timeout(wait) {
                return;
            }
        }
    }

    fn step(&mut self) -> Duration {
        if let Some(t) = self.next_try {
            if Instant::now() < t {
                return t - Instant::now();
            }
        }
        let (map, listed, sources_due, batch) = {
            let mut g = self.shared.lock();
            if g.map.is_empty() {
                return Duration::from_secs(3600);
            }
            // (codes heard close together go in one request)
            if let Some(s) = g.since {
                if s.elapsed() < GATHER {
                    return GATHER - s.elapsed();
                }
            }
            let mut batch: Vec<((u8, u16), Vec<(u8, u8)>)> = Vec::new();
            let keys: Vec<(u8, u16)> = g.want.keys().copied().take(MAX_ENSEMBLES).collect();
            for k in keys {
                let set = g.want.get_mut(&k).expect("key taken from the map");
                let codes: Vec<(u8, u8)> = set.iter().copied().take(MAX_CODES).collect();
                for c in &codes {
                    set.remove(c);
                }
                if set.is_empty() {
                    g.want.remove(&k);
                }
                batch.push((k, codes));
            }
            g.since = if g.want.is_empty() { None } else { Some(Instant::now().checked_sub(GATHER).unwrap_or_else(Instant::now)) };
            (g.map.clone(), g.listed, now() - g.cache.sources_at >= SOURCES_FRESH, batch)
        };
        let mut failed = None;
        if sources_due {
            match get_sources(&map) {
                Ok((s, version)) => {
                    let t = now();
                    let mut g = self.shared.lock();
                    let new = g.cache.sources != s;
                    g.changed |= new;
                    g.sources_changed |= new;
                    g.cache.sources = s;
                    g.cache.sources_at = t;
                    if take_map_version(&mut g.cache, version, t) {
                        log::info!("MagicDAB list: the map's transmitters changed, the codes heard are asked again");
                    }
                }
                Err(e) => failed = Some(e),
            }
        }
        if !batch.is_empty() && failed.is_none() {
            match lookup(&map, listed.then_some(self.install.as_str()), &batch) {
                Ok(found) => {
                    let t = now();
                    let mut g = self.shared.lock();
                    let mut named = 0;
                    for ((ecc, eid), codes) in &batch {
                        for &c in codes {
                            let txs = found.get(&(*ecc, *eid, c)).cloned().unwrap_or_default();
                            named += usize::from(!txs.is_empty());
                            g.cache.codes.insert(key(*ecc, *eid, c), Entry { at: t, txs });
                        }
                    }
                    while g.cache.codes.len() > MAX_ENTRIES {
                        let Some(oldest) = g.cache.codes.iter().min_by_key(|(_, e)| e.at).map(|(k, _)| k.clone()) else { break };
                        g.cache.codes.remove(&oldest);
                    }
                    g.changed = true;
                    let asked: usize = batch.iter().map(|(_, c)| c.len()).sum();
                    log::info!("MagicDAB list: {named} of {asked} TII codes named by the map");
                }
                Err(e) => {
                    // (asked again later: back into the queue)
                    let mut g = self.shared.lock();
                    for (k, codes) in batch {
                        g.want.entry(k).or_default().extend(codes);
                    }
                    failed = Some(e);
                }
            }
        }
        if let Some(e) = failed {
            // (no internet on the road: quietly later, the answers of before serve)
            self.failures += 1;
            let wait = (RETRY * 2u32.pow(self.failures.min(5) - 1)).min(RETRY_MAX);
            log::debug!("MagicDAB list: the map not asked ({e}), again in {} s", wait.as_secs());
            self.next_try = Some(Instant::now() + wait);
            return wait;
        }
        self.failures = 0;
        self.next_try = None;
        self.save();
        if self.shared.lock().want.is_empty() {
            Duration::from_secs(3600)
        } else {
            Duration::from_millis(100)
        }
    }

    fn save(&self) {
        let txt = serde_json::to_string(&self.shared.lock().cache);
        if let Ok(txt) = txt {
            let p = file(&self.dir);
            let tmp = p.with_extension("json.tmp");
            if std::fs::write(&tmp, txt).is_ok() {
                let _ = std::fs::rename(&tmp, p);
            }
        }
    }
}

fn agent() -> String {
    format!("MagicDAB/{}", crate::radio::VERSION)
}

fn read(mut resp: ureq::http::Response<ureq::Body>) -> Result<Value, String> {
    let status = resp.status().as_u16();
    if status != 200 {
        return Err(format!("HTTP {status}"));
    }
    let data = resp.body_mut().with_config().limit(512 << 10).read_to_vec().map_err(|e| e.to_string())?;
    serde_json::from_slice(&data).map_err(|e| e.to_string())
}

/// The sources and the version of the map's answers (None from a map without it).
fn get_sources(map: &str) -> Result<(Vec<Source>, Option<String>), String> {
    let resp = ureq::get(&format!("{map}/api/v1/txdb/sources"))
        .header("User-Agent", agent().as_str())
        .header("Accept", "application/json")
        .config()
        .timeout_global(Some(TIMEOUT))
        .http_status_as_error(false)
        .max_redirects(0)
        .build()
        .call()
        .map_err(|e| e.to_string())?;
    let v = read(resp)?;
    let sources = parse_sources(&v).ok_or("no sources in the answer")?;
    Ok((sources, v["version"].as_str().map(str::to_string)))
}

fn parse_sources(v: &Value) -> Option<Vec<Source>> {
    Some(
        v["sources"]
            .as_array()?
            .iter()
            .filter_map(|s| serde_json::from_value::<Source>(s.clone()).ok())
            .filter(|s| !s.id.is_empty())
            .collect(),
    )
}

type Found = HashMap<(u8, u16, (u8, u8)), Vec<RemoteTx>>;

fn lookup(map: &str, install: Option<&str>, batch: &[((u8, u16), Vec<(u8, u8)>)]) -> Result<Found, String> {
    let body = json!({"ensembles": batch.iter().map(|((ecc, eid), codes)| json!({
        "ecc": format!("{ecc:02X}"),
        "eid": format!("{eid:04X}"),
        "codes": codes.iter().map(|(m, s)| format!("{m}-{s}")).collect::<Vec<_>>(),
    })).collect::<Vec<_>>()});
    let mut req = ureq::post(&format!("{map}/api/v1/txdb/lookup"))
        .header("User-Agent", agent().as_str())
        .header("Accept", "application/json")
        .header("Content-Type", "application/json");
    if let Some(install) = install {
        req = req.header("X-MagicDAB-Install", install);
    }
    let resp = req
        .config()
        .timeout_global(Some(TIMEOUT))
        .http_status_as_error(false)
        .max_redirects(0)
        .build()
        .send(body.to_string().as_bytes())
        .map_err(|e| e.to_string())?;
    parse_lookup(&read(resp)?).ok_or_else(|| "no ensembles in the answer".into())
}

fn parse_lookup(v: &Value) -> Option<Found> {
    let mut out = Found::new();
    for e in v["ensembles"].as_array()? {
        let (Some(ecc), Some(eid)) = (
            e["ecc"].as_str().and_then(|s| u8::from_str_radix(s, 16).ok()),
            e["eid"].as_str().and_then(|s| u16::from_str_radix(s, 16).ok()),
        ) else {
            continue;
        };
        let Some(txs) = e["transmitters"].as_object() else { continue };
        for (code, list) in txs {
            let Some((m, s)) = code.split_once('-').and_then(|(m, s)| Some((m.parse().ok()?, s.parse().ok()?))) else { continue };
            let list: Vec<RemoteTx> = list
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|t| serde_json::from_value::<RemoteTx>(t.clone()).ok())
                .filter(|t| t.lat.abs() <= 90.0 && t.lon.abs() <= 180.0 && !t.site.is_empty())
                .collect();
            if !list.is_empty() {
                out.insert((ecc, eid, (m, s)), list);
            }
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_answer_of_the_map_becomes_transmitters() {
        let v = json!({"generated": 1, "sources": ["radiopolska"], "ensembles": [
            {"ecc": "E2", "eid": "3C9A", "transmitters": {
                "8-5": [{"site": "Westmoor/Radio Mast", "country": "PL", "block": "11B", "label": "Example Mux",
                         "lat": 52.2, "lon": 18.3, "alt": 100, "height": 291, "pol": "v", "freqKhz": 218640, "erpKw": 15.1, "src": "radiopolska",
                         "url": "https://radiopolska.pl/wykaz/obiekt/4"}],
                "x-y": [{"site": "bad code"}],
                "8-7": [{"site": "", "lat": 1.0, "lon": 1.0}]}},
            {"ecc": "zz", "eid": "3C9A", "transmitters": {}}]});
        let found = parse_lookup(&v).unwrap();
        assert_eq!(found.len(), 1);
        let tx = &found[&(0xE2, 0x3C9A, (8, 5))][0];
        assert_eq!(tx.site, "Westmoor/Radio Mast");
        assert_eq!(tx.freq_khz, Some(218640));
        assert_eq!(tx.src, "radiopolska");
        assert_eq!(tx.url.as_deref(), Some("https://radiopolska.pl/wykaz/obiekt/4"));
    }

    #[test]
    fn codes_answered_are_not_asked_again_and_become_the_list() {
        let (wake, _woken) = crossbeam_channel::bounded(1);
        let r = Remote { shared: Arc::new(Mutex::new(Shared::default())), wake };
        {
            let mut g = r.shared.lock();
            g.cache.sources_at = now();
            let tx = RemoteTx {
                site: "Eastbrook/Water Tower".into(),
                country: "PL".into(),
                block: "11B".into(),
                lat: 52.07,
                lon: 17.57,
                src: "radiopolska".into(),
                ..Default::default()
            };
            g.cache.codes.insert(key(0xE2, 0x3C9A, (8, 7)), Entry { at: now(), txs: vec![tx] });
            // (a code the map did not know, a day ago: asked again)
            g.cache.codes.insert(key(0xE2, 0x3C9A, (9, 9)), Entry { at: now() - MISS - 1, txs: vec![] });
        }
        r.want("https://map.example/", false, 0xE2, 0x3C9A, &[(8, 7), (8, 5), (9, 9)]);
        assert!(!r.shared.lock().listed);
        let g = r.shared.lock();
        assert_eq!(g.map, "https://map.example");
        assert_eq!(g.want[&(0xE2, 0x3C9A)].iter().copied().collect::<Vec<_>>(), vec![(8, 5), (9, 9)]);
        drop(g);
        let list = r.transmitters();
        let t = &list[&(0x3C9A, 8, 7)][0];
        assert_eq!(
            (t.ecc, t.main, t.sub, t.location.as_str(), t.src.as_deref()),
            (0xE2, 8, 7, "Eastbrook/Water Tower", Some("radiopolska"))
        );
    }

    #[test]
    fn sources_of_the_answer() {
        let s = parse_sources(&json!({"sources": [
            {"id": "radiopolska", "name": "RadioPolska", "licence": "CC BY 4.0", "licenceUrl": "https://creativecommons.org/licenses/by/4.0/",
             "url": "https://radiopolska.pl/wykaz/", "attribution": "© RadioPolska", "transmitters": 69},
            {"name": "no id"}]})).unwrap();
        assert_eq!(s.len(), 1);
        assert_eq!(s[0].licence_url, "https://creativecommons.org/licenses/by/4.0/");
    }

    #[test]
    fn a_cache_of_an_older_shape_is_asked_anew_but_kept() {
        let t = now();
        // (a file from before the version: version 0)
        let mut c: Cache = serde_json::from_str(r#"{"codes": {}, "sources": [], "sources_at": 0}"#).unwrap();
        assert_eq!(c.version, 0);
        c.codes.insert("E2|5D27|4|1".into(), Entry { at: t - 3600, txs: vec![RemoteTx::default()] });
        assert!(fresh(&c.codes["E2|5D27|4|1"], t));
        stale_if_old(&mut c, t);
        assert_eq!(c.version, CACHE_VERSION);
        assert!(!fresh(&c.codes["E2|5D27|4|1"], t));
        assert_eq!(c.codes.len(), 1);
        // (a cache of this shape stays as it is)
        c.codes.get_mut("E2|5D27|4|1").unwrap().at = t - 3600;
        stale_if_old(&mut c, t);
        assert!(fresh(&c.codes["E2|5D27|4|1"], t));
    }

    #[test]
    fn a_new_version_of_the_map_asks_every_code_again() {
        let t = now();
        let k = "E2|3C9A|8|5";
        let mut c = Cache::default();
        c.codes.insert(k.into(), Entry { at: t - 3600, txs: vec![RemoteTx::default()] });
        // (a map without versions, then the first version known: nothing asked again)
        assert!(!take_map_version(&mut c, None, t));
        assert!(!take_map_version(&mut c, Some(String::new()), t));
        assert!(!take_map_version(&mut c, Some("aaaa".into()), t));
        assert!(fresh(&c.codes[k], t));
        // (the same version again: still fresh)
        assert!(!take_map_version(&mut c, Some("aaaa".into()), t));
        assert!(fresh(&c.codes[k], t));
        // (another version: asked again, the transmitters kept until then)
        assert!(take_map_version(&mut c, Some("bbbb".into()), t));
        assert!(!fresh(&c.codes[k], t));
        assert_eq!(c.codes[k].txs.len(), 1);
        assert_eq!(c.map_version, "bbbb");
        // (a map that drops the field later keeps what it had)
        assert!(!take_map_version(&mut c, None, t));
        assert_eq!(c.map_version, "bbbb");
    }
}
