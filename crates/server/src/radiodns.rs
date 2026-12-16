//! RadioDNS service information lookup (ETSI TS 103 270 / TS 102 818):
//! DNS CNAME + SRV resolution, SI.xml download and logo retrieval, the
//! programme information of the days asked for (PI.xml).
//! Runs in a background thread and reports back to the radio thread.

use crate::radio::Command;
use crossbeam_channel::{Receiver, Sender};
use std::net::UdpSocket;
use std::time::Duration;

pub struct Request {
    pub sid: u32,
    pub ecc: u8,
    pub eid: u16,
    pub scids: u8,
    /// Other ensembles the service was received on: broadcasters often register
    /// only some of them, the information is the same. Only those where it has
    /// the same name: two stations with one SId and ECC (KITE101! and
    /// MÖWE JAZZ, both C5A7 on two multiplexes) are not one station.
    pub other_eids: Vec<u16>,
    /// The service's label: its logos are kept with it (a station of the same
    /// SId elsewhere does not show them).
    pub label: String,
    /// Stations received here: of the further services of a document only
    /// these are fetched (a large broadcaster's lists about a thousand).
    pub known: std::sync::Arc<std::collections::HashSet<u32>>,
    /// The logos are wanted (SI.xml).
    pub logos: bool,
    /// Days (YYYYMMDD) whose programme information is wanted (PI.xml).
    pub pi_days: Vec<String>,
}

/// A PI document of a service: its schedule of a day.
pub struct PiDocument {
    pub sid: u32,
    pub url: String,
    pub host: String,
    pub xml: String,
}

/// Downloads of logos are paced: a document names hundreds, and they share
/// the receiver's line with the listeners.
const LOGO_PACE: Duration = Duration::from_millis(250);

/// A downloaded SI.xml document.
pub struct SiDocument {
    pub url: String,
    pub host: String,
    pub xml: String,
}

pub struct LogoResult {
    pub sid: u32,
    pub ecc: u8,
    /// The station the logo is of (its label here, or its name in the SI
    /// document): where two stations share the SId, spi.rs gives it to the
    /// one of that name.
    pub label: Option<String>,
    /// The ensemble the station was received on when its logo was asked for
    /// (none for the further services of a document).
    pub eid: Option<u16>,
    pub width: u16,
    pub height: u16,
    pub url: String,
    pub data: Vec<u8>,
}

// ------------------------------------------------------------------ DNS

fn nameserver() -> String {
    if let Ok(s) = std::fs::read_to_string("/etc/resolv.conf") {
        for l in s.lines() {
            let l = l.trim();
            if let Some(ns) = l.strip_prefix("nameserver") {
                let ns = ns.trim();
                if ns.contains(':') && !ns.contains('.') {
                    return format!("[{ns}]:53");
                }
                return format!("{ns}:53");
            }
        }
    }
    "1.1.1.1:53".to_string()
}

fn encode_name(name: &str, out: &mut Vec<u8>) {
    for label in name.trim_end_matches('.').split('.') {
        out.push(label.len() as u8);
        out.extend_from_slice(label.as_bytes());
    }
    out.push(0);
}

fn read_name(msg: &[u8], mut i: usize) -> Option<(String, usize)> {
    let mut labels = Vec::new();
    let mut end = None;
    let mut jumps = 0;
    loop {
        let len = *msg.get(i)? as usize;
        if len == 0 {
            i += 1;
            break;
        }
        if len & 0xC0 == 0xC0 {
            let ptr = ((len & 0x3F) << 8) | *msg.get(i + 1)? as usize;
            if end.is_none() {
                end = Some(i + 2);
            }
            i = ptr;
            jumps += 1;
            if jumps > 20 {
                return None;
            }
            continue;
        }
        labels.push(String::from_utf8_lossy(msg.get(i + 1..i + 1 + len)?).to_string());
        i += 1 + len;
    }
    Some((labels.join("."), end.unwrap_or(i)))
}

/// Answers of the given record type: (type, data offset, data length).
fn query(name: &str, qtype: u16) -> Option<(Vec<u8>, Vec<(u16, usize, usize)>)> {
    let server = nameserver();
    let sock = UdpSocket::bind(if server.starts_with('[') { "[::]:0" } else { "0.0.0.0:0" }).ok()?;
    sock.set_read_timeout(Some(Duration::from_secs(3))).ok()?;
    let id: u16 = rand::random();
    let mut q = Vec::new();
    q.extend_from_slice(&id.to_be_bytes());
    q.extend_from_slice(&[0x01, 0x00, 0, 1, 0, 0, 0, 0, 0, 0]);
    encode_name(name, &mut q);
    q.extend_from_slice(&qtype.to_be_bytes());
    q.extend_from_slice(&[0, 1]);
    // (connected: only what the server asked sends reaches the socket)
    sock.connect(server).ok()?;
    sock.send(&q).ok()?;
    let mut buf = vec![0u8; 4096];
    let n = sock.recv(&mut buf).ok()?;
    answers_to(name, id, &buf[..n])
}

/// The answers of a DNS message, if it answers the question `id` for `name`.
fn answers_to(name: &str, id: u16, msg: &[u8]) -> Option<(Vec<u8>, Vec<(u16, usize, usize)>)> {
    let msg = msg.to_vec();
    if msg.len() < 12 || u16::from_be_bytes([msg[0], msg[1]]) != id {
        return None;
    }
    let qd = u16::from_be_bytes([msg[4], msg[5]]) as usize;
    let an = u16::from_be_bytes([msg[6], msg[7]]) as usize;
    if qd != 1 {
        return None;
    }
    let mut i = 12;
    for _ in 0..qd {
        let (asked, e) = read_name(&msg, i)?;
        if !asked.eq_ignore_ascii_case(name.trim_end_matches('.')) {
            return None;
        }
        i = e + 4;
    }
    let mut answers = Vec::new();
    for _ in 0..an {
        let (_, e) = read_name(&msg, i)?;
        i = e;
        let t = u16::from_be_bytes([*msg.get(i)?, *msg.get(i + 1)?]);
        let rdlen = u16::from_be_bytes([*msg.get(i + 8)?, *msg.get(i + 9)?]) as usize;
        answers.push((t, i + 10, rdlen));
        i += 10 + rdlen;
    }
    Some((msg, answers))
}

pub(crate) fn cname(name: &str) -> Option<String> {
    let (msg, ans) = query(name, 5)?;
    ans.iter().find(|a| a.0 == 5).and_then(|a| read_name(&msg, a.1).map(|(n, _)| n))
}

pub(crate) fn srv(name: &str) -> Option<(String, u16)> {
    let (msg, ans) = query(name, 33)?;
    let a = ans.iter().find(|a| a.0 == 33)?;
    let port = u16::from_be_bytes([*msg.get(a.1 + 4)?, *msg.get(a.1 + 5)?]);
    let (target, _) = read_name(&msg, a.1 + 6)?;
    Some((target, port))
}

/// TXT records of a name (the strings of each record joined); None when the
/// lookup failed, empty when there are none.
pub(crate) fn txt(name: &str) -> Option<Vec<String>> {
    let (msg, ans) = query(name, 16)?;
    Some(ans.iter().filter(|a| a.0 == 16).filter_map(|&(_, at, len)| txt_strings(msg.get(at..at + len)?)).collect())
}

/// Character strings of TXT data (each a length byte and the text).
fn txt_strings(data: &[u8]) -> Option<String> {
    let mut out = String::new();
    let mut i = 0;
    while i < data.len() {
        let n = data[i] as usize;
        out.push_str(&String::from_utf8_lossy(data.get(i + 1..i + 1 + n)?));
        i += 1 + n;
    }
    Some(out)
}

// ------------------------------------------------------------------ XML

struct Tag {
    name: String,
    closing: bool,
    attrs: Vec<(String, String)>,
}

fn unescape(s: &str) -> String {
    s.replace("&amp;", "&").replace("&lt;", "<").replace("&gt;", ">").replace("&quot;", "\"").replace("&apos;", "'")
}

fn tags(xml: &str) -> Vec<Tag> {
    let mut out = Vec::new();
    let mut rest = xml;
    while let Some(start) = rest.find('<') {
        rest = &rest[start + 1..];
        let Some(end) = rest.find('>') else { break };
        let body = &rest[..end];
        rest = &rest[end + 1..];
        if body.starts_with('?') || body.starts_with('!') {
            continue;
        }
        let closing = body.starts_with('/');
        let body = body.trim_start_matches('/').trim_end_matches('/');
        let mut parts = body.splitn(2, char::is_whitespace);
        let name = parts.next().unwrap_or("").to_string();
        let name = name.rsplit(':').next().unwrap_or("").to_string();
        let mut attrs = Vec::new();
        let mut a = parts.next().unwrap_or("");
        while let Some(eq) = a.find('=') {
            let key = a[..eq].trim().to_string();
            let after = a[eq + 1..].trim_start();
            let q = after.chars().next().unwrap_or('"');
            if q != '"' && q != '\'' {
                break;
            }
            let Some(close) = after[1..].find(q) else { break };
            attrs.push((key, unescape(&after[1..1 + close])));
            a = &after[close + 2..];
        }
        out.push(Tag { name, closing, attrs });
    }
    out
}

/// Logos (url, width, height, mime) of the service with the given bearer in an SI document.
fn logos_for_bearer(xml: &str, bearer: &str) -> Vec<(String, u16, u16, Option<String>)> {
    let bearer = bearer.to_ascii_lowercase();
    logos_where(xml, |id| id == bearer)
}

/// Logos of the service whose bearer ids (lower case) satisfy `matches`.
fn logos_where(xml: &str, matches: impl Fn(&str) -> bool) -> Vec<(String, u16, u16, Option<String>)> {
    let mut result = Vec::new();
    let mut in_service = false;
    let mut matched = false;
    let mut current = Vec::new();
    for t in tags(xml) {
        match (t.name.as_str(), t.closing) {
            ("service", false) => {
                in_service = true;
                matched = false;
                current.clear();
            }
            ("service", true) => {
                if matched {
                    result.append(&mut current);
                }
                in_service = false;
            }
            ("bearer", false) if in_service => {
                if t.attrs.iter().any(|(k, v)| k == "id" && matches(&v.to_ascii_lowercase())) {
                    matched = true;
                }
            }
            ("multimedia", false) if in_service => {
                let get = |k: &str| t.attrs.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone());
                if let Some(url) = get("url") {
                    let w = get("width").and_then(|v| v.parse().ok()).unwrap_or(0);
                    let h = get("height").and_then(|v| v.parse().ok()).unwrap_or(0);
                    current.push((url, w, h, get("mimeValue")));
                }
            }
            _ => {}
        }
    }
    result
}

/// The name of every service with a DAB bearer in an SI document (its
/// medium name, else the short or long one), by (ECC, SId).
fn service_names(xml: &str) -> std::collections::HashMap<(u8, u32), String> {
    let mut out = std::collections::HashMap::new();
    let mut rest = xml;
    while let Some(start) = rest.find("<service>").or_else(|| rest.find("<service ")) {
        let block = &rest[start..];
        let end = block.find("</service>").map_or(block.len(), |e| e + 10);
        let (b, after) = block.split_at(end);
        let text = |tag: &str| {
            let open = b.find(&format!("<{tag}"))?;
            let from = open + b[open..].find('>')? + 1;
            let to = from + b[from..].find(&format!("</{tag}>"))?;
            // (a name, not a document: 64 characters at most)
            Some(unescape(b[from..to].trim()).chars().take(64).collect::<String>()).filter(|s| !s.is_empty())
        };
        if let Some(name) = text("mediumName").or_else(|| text("shortName")).or_else(|| text("longName")) {
            let mut at = b;
            while let Some(i) = at.find("id=\"dab:") {
                let id = &at[i + 4..];
                let id = &id[..id.find('"').unwrap_or(0)];
                let parts: Vec<&str> = id.trim_start_matches("dab:").split('.').collect();
                if parts.len() == 4 && parts[0].len() == 3 && parts[3] == "0" {
                    if let (Some(Ok(ecc)), Ok(sid)) =
                        (parts[0].get(1..).map(|x| u8::from_str_radix(x, 16)), u32::from_str_radix(parts[2], 16))
                    {
                        out.entry((ecc, sid)).or_insert_with(|| name.clone());
                    }
                }
                // (past `id="dab:`, 8 bytes of ASCII: always a character boundary)
                at = &at[i + 8..];
            }
        }
        rest = after;
    }
    out
}

/// A station name for comparing: its letters and digits, small.
pub fn name_key(s: &str) -> String {
    // (64 at most: the pairs compared are quadratic in it)
    s.chars().filter(|c| c.is_alphanumeric()).flat_map(|c| c.to_lowercase()).take(64).collect()
}

/// How alike two station names are, 0..1: one within the other 1 ("KITE101!" and
/// "Kite 101", "Kite" and "Kite North"), else the share of letter pairs they
/// have in common ("R.KESTREL" and "Radio Kestrel" 0.67; "Radio OXBOW" and
/// "Lotus Café Radio" 0.36, by "radio" alone; "KITE101!" and "MÖWE JAZZ" 0).
/// As similar() of the web (util.ts) and of the map.
pub fn similar(a: &str, b: &str) -> f64 {
    let (a, b) = (name_key(a), name_key(b));
    if a.is_empty() || b.is_empty() {
        return 0.0;
    }
    if a.contains(&b) || b.contains(&a) {
        return 1.0;
    }
    let pairs = |s: &str| -> Vec<(char, char)> {
        let c: Vec<char> = s.chars().collect();
        c.windows(2).map(|w| (w[0], w[1])).collect()
    };
    let (x, mut y) = (pairs(&a), pairs(&b));
    let total = x.len() + y.len();
    let mut common = 0;
    for p in &x {
        if let Some(i) = y.iter().position(|q| q == p) {
            y.swap_remove(i);
            common += 1;
        }
    }
    if total == 0 {
        0.0
    } else {
        2.0 * common as f64 / total as f64
    }
}

/// Two station names that are one station: at least half alike.
pub fn same_station(a: &str, b: &str) -> bool {
    similar(a, b) >= 0.5
}

/// Logos of every service with a DAB bearer (GCC form) in an SI document:
/// (ECC, SId, url, width, height, mime).
fn all_dab_logos(xml: &str) -> Vec<(u8, u32, String, u16, u16, Option<String>)> {
    let mut result = Vec::new();
    let mut ids: Vec<(u8, u32)> = Vec::new();
    let mut current: Vec<(String, u16, u16, Option<String>)> = Vec::new();
    for t in tags(xml) {
        match (t.name.as_str(), t.closing) {
            ("service", false) => {
                ids.clear();
                current.clear();
            }
            ("service", true) => {
                for &(ecc, sid) in &ids {
                    for (url, w, h, mime) in &current {
                        result.push((ecc, sid, url.clone(), *w, *h, mime.clone()));
                    }
                }
            }
            ("bearer", false) => {
                let id = t.attrs.iter().find(|(k, _)| k == "id").map(|(_, v)| v.to_ascii_lowercase()).unwrap_or_default();
                // dab:<gcc>.<eid>.<sid>.<scids>, gcc = country digit + ECC; a secondary
                // component (scids 1, 2...) is not the station itself
                let parts: Vec<&str> = id.strip_prefix("dab:").unwrap_or("").split('.').collect();
                if parts.len() == 4 && parts[0].len() == 3 && parts[3] == "0" {
                    if let (Some(Ok(ecc)), Ok(sid)) =
                        (parts[0].get(1..).map(|x| u8::from_str_radix(x, 16)), u32::from_str_radix(parts[2], 16))
                    {
                        if !ids.contains(&(ecc, sid)) {
                            ids.push((ecc, sid));
                        }
                    }
                }
            }
            ("multimedia", false) => {
                let get = |k: &str| t.attrs.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone());
                if let Some(url) = get("url") {
                    let w = get("width").and_then(|v| v.parse().ok()).unwrap_or(0);
                    let h = get("height").and_then(|v| v.parse().ok()).unwrap_or(0);
                    current.push((url, w, h, get("mimeValue")));
                }
            }
            _ => {}
        }
    }
    result
}

/// An address in the internet: not this machine, not a network behind it
/// (private, link-local, carrier NAT), no multicast.
pub(crate) fn public_address(ip: std::net::IpAddr) -> bool {
    let ip = crate::access::normalize(ip);
    let other = match ip {
        std::net::IpAddr::V4(a) => a.is_multicast() || a.is_broadcast() || a.octets()[0] == 0,
        std::net::IpAddr::V6(a) => a.is_multicast(),
    };
    !crate::access::is_local(ip) && !other
}

/// The names broadcasters give (the SPI and RadioVIS servers of their
/// RadioDNS entries, the addresses of logos and slides in what those send)
/// lead to addresses in the internet only. A name of this machine or of a
/// host in its network would have the receiver fetch from there for whoever
/// sets up such an entry or answers on the way. Every name is resolved here,
/// a redirect's too, and the connection goes to what was checked.
#[derive(Debug, Default)]
struct PublicOnly(ureq::unversioned::resolver::DefaultResolver);

impl ureq::unversioned::resolver::Resolver for PublicOnly {
    fn resolve(
        &self,
        uri: &ureq::http::Uri,
        config: &ureq::config::Config,
        timeout: ureq::unversioned::transport::NextTimeout,
    ) -> Result<ureq::unversioned::resolver::ResolvedSocketAddrs, ureq::Error> {
        let all = self.0.resolve(uri, config, timeout)?;
        // (a proxy of the system's settings: this is its address, the name is resolved by it)
        if config.proxy().is_some() {
            return Ok(all);
        }
        let mut public = self.empty();
        for a in all.iter().filter(|a| public_address(a.ip())) {
            public.push(*a);
        }
        if public.is_empty() {
            log::debug!("{uri}: not fetched, an address of this machine or a private network");
            return Err(ureq::Error::Io(std::io::Error::new(std::io::ErrorKind::PermissionDenied, "not an address in the internet")));
        }
        Ok(public)
    }
}

pub(crate) fn http_get(url: &str) -> Option<Vec<u8>> {
    static AGENT: std::sync::OnceLock<ureq::Agent> = std::sync::OnceLock::new();
    let agent = AGENT.get_or_init(|| {
        // (a stalled server must not stop the lookups of all other services)
        let config =
            ureq::Agent::config_builder().timeout_global(Some(std::time::Duration::from_secs(30))).user_agent("MagicDAB/0.1").build();
        ureq::Agent::with_parts(config, ureq::unversioned::transport::DefaultConnector::default(), PublicOnly::default())
    });
    let mut resp = agent.get(url).call().ok()?;
    resp.body_mut().with_config().limit(4 << 20).read_to_vec().ok()
}

/// SI.xml downloads of the last minutes (one document serves many services).
type SiCache = std::collections::HashMap<String, (std::time::Instant, Vec<u8>)>;

/// SI documents whose logos have all been downloaded (once per run).
static COMPLETE: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

fn lookup(req: &Request, cache: &mut SiCache, docs: &mut Vec<SiDocument>, pis: &mut Vec<PiDocument>) -> Vec<LogoResult> {
    let gcc = format!("{:x}{:02x}", (req.sid >> 12) & 0xF, req.ecc);
    // the ensemble received, then the others the service is known from
    let mut found = None;
    for eid in std::iter::once(req.eid).chain(req.other_eids.iter().copied()) {
        let fqdn = format!("{}.{:04x}.{:04x}.{}.dab.radiodns.org", req.scids, req.sid, eid, gcc);
        if let Some(t) = cname(&fqdn) {
            found = Some((eid, t));
            break;
        }
        log::debug!("RadioDNS: no CNAME for {fqdn}");
    }
    let Some((eid, target)) = found else { return Vec::new() };
    if eid != req.eid {
        log::info!("RadioDNS: {:04X} has no entry for ensemble {:04X}, found through {eid:04X}", req.sid, req.eid);
    }
    let Some((host, port)) = srv(&format!("_radiospi._tcp.{target}")).or_else(|| srv(&format!("_radioepg._tcp.{target}"))) else {
        log::debug!("RadioDNS: {target} has no SPI service");
        return Vec::new();
    };
    let host = host.trim_end_matches('.');
    let scheme = if port == 443 { "https" } else { "http" };
    let base = if (scheme == "http" && port == 80) || (scheme == "https" && port == 443) {
        format!("{scheme}://{host}")
    } else {
        format!("{scheme}://{host}:{port}")
    };
    let spi = Spi { base: &base, host, gcc: &gcc, eid };
    let logos = if req.logos { spi.logos(req, cache, docs) } else { Vec::new() };
    for day in &req.pi_days {
        if let Some(pi) = spi.programme_information(req, day, cache, docs) {
            pis.push(pi);
        }
    }
    logos
}

/// The SPI application of a service found through RadioDNS.
struct Spi<'a> {
    /// scheme://host[:port]
    base: &'a str,
    host: &'a str,
    gcc: &'a str,
    /// The ensemble the service was found through.
    eid: u16,
}

impl Spi<'_> {
    /// The SI document (one serves many services: kept for some minutes, and
    /// so is a failed download, not tried again for each of them).
    fn service_information(&self, cache: &mut SiCache, docs: &mut Vec<SiDocument>) -> Option<Vec<u8>> {
        let si_url = format!("{}/radiodns/spi/3.1/SI.xml", self.base);
        match cache.get(&si_url) {
            Some((t, d)) if t.elapsed() < Duration::from_secs(600) => (!d.is_empty()).then(|| d.clone()),
            _ => {
                let Some(d) = http_get(&si_url).filter(|d| !d.is_empty()) else {
                    log::info!("RadioDNS: cannot download SI.xml from {}", self.base);
                    cache.insert(si_url, (std::time::Instant::now(), Vec::new()));
                    return None;
                };
                cache.insert(si_url.clone(), (std::time::Instant::now(), d.clone()));
                docs.push(SiDocument { url: si_url, host: self.host.to_string(), xml: String::from_utf8_lossy(&d).to_string() });
                Some(d)
            }
        }
    }

    fn logos(&self, req: &Request, cache: &mut SiCache, docs: &mut Vec<SiDocument>) -> Vec<LogoResult> {
        let (base, gcc, eid) = (self.base, self.gcc, self.eid);
        let Some(si) = self.service_information(cache, docs) else { return Vec::new() };
        let si_url = format!("{base}/radiodns/spi/3.1/SI.xml");
        let xml = String::from_utf8_lossy(&si);
        let bearer = format!("dab:{}.{:04x}.{:04x}.{}", gcc, eid, req.sid, req.scids);
        let mut refs = logos_for_bearer(&xml, &bearer);
        if refs.is_empty() {
            // the document may list the service on other ensembles only
            let (head, tail) = (format!("dab:{gcc}."), format!(".{:04x}.{}", req.sid, req.scids));
            refs = logos_where(&xml, |id| id.len() == bearer.len() && id.starts_with(&head) && id.ends_with(&tail));
        }
        log::info!("RadioDNS: {} logo(s) for {:04X} from {base}", refs.len(), req.sid);
        let mut out = Vec::new();
        for (url, w, h, _) in refs {
            let full = if url.starts_with("http") { url.clone() } else { format!("{base}/{}", url.trim_start_matches('/')) };
            std::thread::sleep(LOGO_PACE);
            if let Some(data) = http_get(&full) {
                out.push(LogoResult {
                    sid: req.sid,
                    ecc: req.ecc,
                    label: Some(req.label.clone()).filter(|l| !l.is_empty()),
                    eid: Some(req.eid),
                    width: w,
                    height: h,
                    url: full,
                    data,
                });
            }
        }
        // the logos of all other services of the document too, so that the SPI view
        // shows them from the local cache
        let first = {
            let mut done = COMPLETE.lock().unwrap();
            if done.contains(&si_url) {
                false
            } else {
                done.push(si_url.clone());
                true
            }
        };
        if first {
            let mut fetched = 0;
            let names = service_names(&xml);
            for (ecc, sid, url, w, h, _) in all_dab_logos(&xml) {
                if (sid == req.sid && ecc == req.ecc) || !req.known.contains(&sid) {
                    continue;
                }
                let full = if url.starts_with("http") { url.clone() } else { format!("{base}/{}", url.trim_start_matches('/')) };
                std::thread::sleep(LOGO_PACE);
                if let Some(data) = http_get(&full) {
                    fetched += 1;
                    out.push(LogoResult {
                        sid,
                        ecc,
                        label: names.get(&(ecc, sid)).cloned(),
                        eid: None,
                        width: w,
                        height: h,
                        url: full,
                        data,
                    });
                }
            }
            log::info!("RadioDNS: {fetched} logo(s) of further services from {base}");
        }
        out
    }

    /// The PI document of a day (TS 102 818 clause 10.3): its address names the
    /// service by its broadcast parameters, or by the identifier the SI
    /// document gives it (TS 103 270); the first that has one.
    fn programme_information(&self, req: &Request, day: &str, cache: &mut SiCache, docs: &mut Vec<SiDocument>) -> Option<PiDocument> {
        let base = self.base;
        let by_bearer = format!("{base}/radiodns/spi/3.1/dab/{}/{:04x}/{:04x}/{}/{day}_PI.xml", self.gcc, self.eid, req.sid, req.scids);
        std::thread::sleep(LOGO_PACE);
        let (url, data) = match http_get(&by_bearer).filter(|d| is_pi(d)) {
            Some(d) => (by_bearer, d),
            None => {
                let si = self.service_information(cache, docs)?;
                let Some((fqdn, id)) = service_identifier(&String::from_utf8_lossy(&si), self.gcc, req.sid, req.scids) else {
                    log::debug!("RadioDNS: no programme information of {:04X} for {day} from {base}", req.sid);
                    return None;
                };
                let url = format!("{base}/radiodns/spi/3.1/id/{fqdn}/{id}/{day}_PI.xml");
                std::thread::sleep(LOGO_PACE);
                let Some(d) = http_get(&url).filter(|d| is_pi(d)) else {
                    log::debug!("RadioDNS: no programme information of {:04X} for {day} from {base}", req.sid);
                    return None;
                };
                (url, d)
            }
        };
        let xml = String::from_utf8_lossy(&data).into_owned();
        log::info!("RadioDNS: programme information of {:04X} for {day}, {} kB, from {base}", req.sid, xml.len() / 1024);
        Some(PiDocument { sid: req.sid, url, host: self.host.to_string(), xml })
    }
}

/// A PI document, not an error page that came with 200.
fn is_pi(data: &[u8]) -> bool {
    let head = String::from_utf8_lossy(&data[..data.len().min(2048)]);
    tags(&head).iter().any(|t| t.name == "epg" && !t.closing)
}

/// The authoritative FQDN and the service identifier the SI document gives
/// the service (its `radiodns` element): checked to be names that go into an
/// address as they are.
fn service_identifier(xml: &str, gcc: &str, sid: u32, scids: u8) -> Option<(String, String)> {
    let (head, tail) = (format!("dab:{gcc}."), format!(".{sid:04x}.{scids}"));
    let mut in_service = false;
    let mut matched = false;
    let mut id = None;
    for t in tags(xml) {
        match (t.name.as_str(), t.closing) {
            ("service", false) => {
                in_service = true;
                matched = false;
                id = None;
            }
            ("service", true) => {
                if matched && id.is_some() {
                    return id;
                }
                in_service = false;
            }
            ("bearer", false) if in_service => {
                let b = t.attrs.iter().find(|(k, _)| k == "id").map(|(_, v)| v.to_ascii_lowercase()).unwrap_or_default();
                if b.starts_with(&head) && b.ends_with(&tail) && b.len() == head.len() + 4 + tail.len() {
                    matched = true;
                }
            }
            ("radiodns", false) if in_service => {
                let get = |k: &str| t.attrs.iter().find(|(n, _)| n == k).map(|(_, v)| v.trim().to_string());
                let name_ok = |s: &str, extra: &str| {
                    !s.is_empty()
                        && s.len() <= 253
                        && !s.starts_with('.')
                        && s.chars().all(|c| c.is_ascii_alphanumeric() || extra.contains(c))
                };
                if let (Some(f), Some(i)) = (get("fqdn"), get("serviceIdentifier")) {
                    if name_ok(&f, ".-") && name_ok(&i, "-_") {
                        id = Some((f, i));
                    }
                }
            }
            _ => {}
        }
    }
    None
}

/// Start the worker thread; returns the request channel.
pub fn spawn(results: Sender<Command>) -> Sender<Request> {
    let (tx, rx): (Sender<Request>, Receiver<Request>) = crossbeam_channel::unbounded();
    std::thread::Builder::new()
        .name("radiodns".into())
        .spawn(move || {
            let mut cache = SiCache::new();
            for req in rx {
                let (mut docs, mut pis) = (Vec::new(), Vec::new());
                let logos = lookup(&req, &mut cache, &mut docs, &mut pis);
                for d in docs {
                    if results.send(Command::RadioDnsDoc(d)).is_err() {
                        return;
                    }
                }
                for p in pis {
                    if results.send(Command::RadioDnsPi(p)).is_err() {
                        return;
                    }
                }
                for logo in logos {
                    if results.send(Command::RadioDnsLogo(logo)).is_err() {
                        return;
                    }
                }
            }
        })
        .expect("radiodns thread");
    tx
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn si_logos() {
        let xml = r#"<serviceInformation><services><service><bearer id="dab:ce1.c7e9.d4a2.0"/>
            <mediaDescription><multimedia url="http://x/a.png" width="32" height="32" mimeValue="image/png"/></mediaDescription>
            </service><service><bearer id="dab:ce1.c7e9.d4a3.0"/><mediaDescription><multimedia url="b.png" width="600" height="600"/></mediaDescription></service></services></serviceInformation>"#;
        let l = logos_for_bearer(xml, "dab:ce1.c7e9.d4a3.0");
        assert_eq!(l.len(), 1);
        assert_eq!(l[0].1, 600);
        // a secondary component (.1) of a station has its own logo, not the station's
        let xml = r#"<serviceInformation><services><service><bearer id="dab:ce1.4a1c.5d27.0"/>
            <mediaDescription><multimedia url="main.png" width="128" height="128"/></mediaDescription></service>
            <service><bearer id="dab:ce1.4a1c.5d27.1"/><mediaDescription><multimedia url="second.png" width="128" height="128"/></mediaDescription>
            </service></services></serviceInformation>"#;
        let all = all_dab_logos(xml);
        assert_eq!(all.iter().map(|l| (l.1, l.2.as_str())).collect::<Vec<_>>(), vec![(0x5d27, "main.png")]);
    }
    #[test]
    fn one_sid_given_to_two_stations_is_not_one_station() {
        assert!(same_station("KITE101!", "Kite 101"));
        assert!(same_station("Kite", "Kite North"));
        assert!(same_station("R.KESTREL", "Radio Kestrel"));
        assert!(!same_station("KITE101!", "MÖWE JAZZ"));
        assert!(!same_station("Radio OXBOW", "Lotus Café Radio"));
        assert!(!same_station("", "x"));
        let xml = r#"<serviceInformation><services>
<service><mediumName xml:lang="en">KITE 101!</mediumName><bearer id="dab:ce1.c7a1.c5a7.0" cost="20"/></service>
<service><shortName>Other</shortName><bearer id="dab:ce1.c7a1.c5a8.0"/><bearer id="dab:ce1.c7a1.c5a8.1"/></service>
</services></serviceInformation>"#;
        let names = service_names(xml);
        assert_eq!(names.get(&(0xE1, 0xC5A7)).map(String::as_str), Some("KITE 101!"));
        assert_eq!(names.get(&(0xE1, 0xC5A8)).map(String::as_str), Some("Other"));
        assert_eq!(names.len(), 2);
    }

    #[test]
    fn bearers_that_are_not_ascii_do_not_stop_the_thread() {
        for xml in [
            r#"<service><shortName>x</shortName><bearer id="dab:é"/></service>"#,
            r#"<service><shortName>x</shortName><bearer id="dab:€.1.c5a7.0"/></service>"#,
            r#"<service><bearer id="dab:€.1.c5a7.0"/><multimedia url="http://x/a.png" width="32" height="32"/></service>"#,
        ] {
            let _ = service_names(xml);
            let _ = all_dab_logos(xml);
        }
        let long = format!("<service><mediumName>{}</mediumName><bearer id=\"dab:ce1.c7a1.c5a7.0\"/></service>", "x".repeat(5000));
        assert_eq!(service_names(&long).get(&(0xE1, 0xC5A7)).map(|n| n.len()), Some(64));
    }

    #[test]
    fn only_addresses_in_the_internet_are_fetched() {
        let ip = |s: &str| s.parse::<std::net::IpAddr>().unwrap();
        for a in ["203.0.113.7", "2001:db8::1", "8.8.8.8"] {
            assert!(public_address(ip(a)), "{a}");
        }
        for a in [
            "127.0.0.1",
            "10.0.0.5",
            "192.168.1.1",
            "172.17.0.1",
            "169.254.169.254",
            "100.64.0.1",
            "0.0.0.0",
            "0.1.2.3",
            "224.0.0.1",
            "255.255.255.255",
            "::1",
            "::",
            "fd00::1",
            "fe80::1",
            "ff02::1",
            "::ffff:127.0.0.1",
            "::ffff:192.168.0.1",
        ] {
            assert!(!public_address(ip(a)), "{a}");
        }
        // an address written as a number in the URL, a name of this machine: nothing fetched
        assert!(http_get("http://127.0.0.1:9/radiodns/spi/3.1/SI.xml").is_none());
        assert!(http_get("http://localhost:9/logo.png").is_none());
        assert!(http_get("http://[::1]:9/logo.png").is_none());
        assert!(http_get("http://169.254.169.254/latest/meta-data/").is_none());
    }

    #[test]
    fn only_the_answer_to_the_question_asked() {
        // an answer for "a.example": header (id 0x1234, 1 question, 0 answers), the question
        let mut msg = vec![0x12, 0x34, 0x81, 0x80, 0, 1, 0, 0, 0, 0, 0, 0];
        encode_name("a.example", &mut msg);
        msg.extend_from_slice(&[0, 5, 0, 1]);
        assert!(answers_to("a.example", 0x1234, &msg).is_some());
        assert!(answers_to("A.Example.", 0x1234, &msg).is_some());
        // another id, another name, no question
        assert!(answers_to("a.example", 0x1235, &msg).is_none());
        assert!(answers_to("b.example", 0x1234, &msg).is_none());
        let mut none = msg.clone();
        none[5] = 0;
        assert!(answers_to("a.example", 0x1234, &none).is_none());
        assert!(answers_to("a.example", 0x1234, &msg[..11]).is_none());
    }

    #[test]
    fn txt_data() {
        assert_eq!(txt_strings(b"\x0513335\x03 | ").as_deref(), Some("13335 | "));
        assert_eq!(txt_strings(b"").as_deref(), Some(""));
        // a string longer than the data
        assert_eq!(txt_strings(b"\x09short"), None);
    }

    #[test]
    fn service_listed_on_other_ensembles() {
        // the station lists two of its ensembles (1001, 1002), not the third (1003)
        let xml = r#"<serviceInformation><services><service><bearer id="dab:4e2.1001.4e2b.0"/><bearer id="dab:4e2.1002.4e2b.0"/>
            <mediaDescription><multimedia url="https://radiodns.example.org/logo/600x600.png" width="600" height="600"/></mediaDescription>
            </service></services></serviceInformation>"#;
        assert!(logos_for_bearer(xml, "dab:4e2.1003.4e2b.0").is_empty());
        let bearer = "dab:4e2.1003.4e2b.0";
        let l = logos_where(xml, |id| id.len() == bearer.len() && id.starts_with("dab:4e2.") && id.ends_with(".4e2b.0"));
        assert_eq!(l.len(), 1);
    }

    #[test]
    fn identifier_of_the_programme_information() {
        let xml = r#"<serviceInformation><services>
            <service><bearer id="dab:4e2.1001.4e2a.0"/><radiodns fqdn="other.example.org" serviceIdentifier="other"/></service>
            <service><bearer id="fm:de.4e2b.09580"/><bearer id="dab:4e2.1002.4e2b.0"/>
            <radiodns fqdn="radio.example.org" serviceIdentifier="station1"/></service>
            <service><bearer id="dab:4e2.1002.4e2c.0"/><radiodns fqdn="../etc" serviceIdentifier="x"/></service>
            <service><bearer id="dab:4e2.1002.4e2d.0"/><radiodns fqdn="radio.example.org" serviceIdentifier="a/../b"/></service>
            </services></serviceInformation>"#;
        // found through another ensemble than the one listed
        assert_eq!(service_identifier(xml, "4e2", 0x4e2b, 0), Some(("radio.example.org".into(), "station1".into())));
        // a secondary component, another country, nothing that can go into an address
        assert_eq!(service_identifier(xml, "4e2", 0x4e2b, 1), None);
        assert_eq!(service_identifier(xml, "5e2", 0x4e2b, 0), None);
        assert_eq!(service_identifier(xml, "4e2", 0x4e2c, 0), None);
        assert_eq!(service_identifier(xml, "4e2", 0x4e2d, 0), None);
        assert!(is_pi(br#"<?xml version="1.0"?><epg xmlns="http://www.worlddab.org/schemas/spi/31"><schedule/></epg>"#));
        assert!(!is_pi(b"<html><head><title>Not found</title></head></html>"));
        assert!(!is_pi(b""));
    }
}
