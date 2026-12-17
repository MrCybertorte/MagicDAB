//! The GPS in the radio thread (gps.rs): a fix that moved the receiver becomes
//! its location; the listeners, the TII view and the server map follow, at
//! most every `APPLY_EVERY` (a receiver in a car moves all the time). The
//! dead zone: the admins get the real TII distances, the others those of the
//! position they may see.

use super::*;
use crate::gps::{distance_m, Fix, GpsSource};

/// A fix this close to the location set does not move it (the wander of a
/// receiver standing still).
const MOVE_M: f64 = 25.0;
/// The new location out to the listeners and the map at most this often.
const APPLY_EVERY: Duration = Duration::from_secs(15);
/// Into the settings file at most this often.
const SAVE_EVERY: Duration = Duration::from_secs(60);

impl Radio {
    pub(super) fn on_gps(&mut self, fix: Fix) {
        // (the phone's fixes come here, not through the GPS thread)
        if fix.source == GpsSource::Phone {
            let mut s = self.gps.status.lock();
            s.state = "fix".into();
            s.message.clear();
            s.last = Some((fix.clone(), Instant::now()));
        }
        // (a fix of a source no longer chosen)
        if fix.source != self.settings.gps.source {
            return;
        }
        let loc = fix.location();
        if self.settings.location.as_ref().is_some_and(|l| distance_m(l, &loc) < MOVE_M) {
            return;
        }
        if self.settings.location.is_none() {
            log::info!("GPS: the receiver's location {:.5}, {:.5}", loc.lat, loc.lon);
        }
        self.settings.location = Some(loc);
        self.gps_pending = true;
        if self.gps_applied.elapsed() >= APPLY_EVERY {
            self.location_changed();
        }
    }

    /// The Android app: no fixes of the phone's GPS (no permission, location
    /// off), or that is over.
    pub(super) fn on_gps_problem(&mut self, problem: String) {
        if self.settings.gps.source != GpsSource::Phone {
            return;
        }
        let mut s = self.gps.status.lock();
        if !problem.is_empty() {
            s.state = "error".into();
            s.message = problem;
        } else if s.state == "error" {
            s.state = if s.last.is_some() { "fix" } else { "waiting" }.into();
            s.message.clear();
        }
    }

    /// A location that waited for `APPLY_EVERY`, the settings file, the
    /// GPS state to the admins' settings when it changed (the position to
    /// about 10 m).
    pub(super) fn gps_tick(&mut self) {
        if self.gps_pending && self.gps_applied.elapsed() >= APPLY_EVERY {
            self.location_changed();
        }
        let status = self.gps.status.lock().clone();
        let fix = status
            .last
            .as_ref()
            .map(|(f, _)| ((f.lat * 1e4).round() as i64, (f.lon * 1e4).round() as i64, f.accuracy.map(|a| a.round() as i64)));
        let key = format!("{}|{}|{fix:?}", status.state, status.message);
        if key != self.gps_status_sent {
            self.gps_status_sent = key;
            self.hub.broadcast(text(&json!({"type": "gpsStatus", "status": status.json()})), |c| c.admin);
        }
    }

    /// What follows a new location: the TII view, the listeners' hello, the
    /// admins' settings, the server map.
    pub(super) fn location_changed(&mut self) {
        self.gps_pending = false;
        self.gps_applied = Instant::now();
        if self.gps_saved.elapsed() >= SAVE_EVERY {
            self.gps_saved = Instant::now();
            self.settings_dirty = true;
        }
        self.server_map.configure(crate::servermap::Target::from_settings(&self.settings), false);
        self.refresh_tii();
        self.broadcast_tii();
        for id in self.hub.ids() {
            let h = self.hello_json(id);
            self.hub.send(id, text(&h));
            if self.hub.is_admin(id) {
                self.hub.send(id, text(&self.settings_json()));
            }
        }
    }

    /// The TII view of the multiplex now: with the position others may see,
    /// and, when the dead zone hides the real one, with that for the admins.
    pub(super) fn refresh_tii(&mut self) {
        // (the MagicDAB list: the map asked for the codes heard it does not answer yet)
        if let (true, Some(eid), Some(ecc)) = (self.settings.txdb.magicdab, self.ensemble.eid, self.ensemble.ecc) {
            let codes: Vec<(u8, u8)> = self.tii_codes.iter().map(|c| (c.main, c.sub)).collect();
            if !codes.is_empty() {
                self.txremote.want(&self.map_url(), self.settings.server_map.enabled, ecc, eid, &codes);
            }
        }
        let public = self.settings.public_location();
        let others = self.channel.as_deref().map(|c| self.eids_on_channel(c)).unwrap_or_default();
        self.tii = super::rx::tii_view(
            &self.txdb,
            public.as_ref(),
            &self.tii_codes,
            self.ensemble.eid.unwrap_or(0),
            &others,
            self.ensemble.ecc,
            self.frequency,
        );
        self.tii_admin = (public != self.settings.location).then(|| self.tii_json());
    }

    /// The server map asked (the MagicDAB list, the station follower's hints):
    /// in one form and over https only, as for the entry on the map
    /// (servermap.rs); another address is the default map.
    pub(super) fn map_url(&self) -> String {
        let u = crate::servermap::canonical_map(&self.settings.server_map.url);
        if u.starts_with("https://") {
            u
        } else {
            crate::servermap::DEFAULT_URL.to_string()
        }
    }

    /// After the transmitter base settings changed: the MagicDAB list in or
    /// out, the preferred list, the TII views anew.
    pub(super) fn txdb_settings_changed(&mut self) {
        self.txdb.prefer_remote = self.settings.txdb.prefer == crate::config::TxdbPrefer::Magicdab;
        self.txdb.set_remote(if self.settings.txdb.magicdab { self.txremote.transmitters() } else { Default::default() });
        self.txremote_list_at = Instant::now().checked_sub(Duration::from_secs(3600)).unwrap_or_else(Instant::now);
        self.refresh_tii();
        self.broadcast_tii();
    }

    /// The MagicDAB list: new answers of the map into the TII views; the codes
    /// of the station list (scans, other multiplexes) given to it every 10 minutes.
    pub(super) fn txremote_tick(&mut self) {
        if !self.settings.txdb.magicdab {
            return;
        }
        if self.txremote.take_changed() {
            self.txdb.set_remote(self.txremote.transmitters());
            self.refresh_tii();
            self.broadcast_tii();
        }
        // (new sources: their attribution to the pages open, as after an import)
        if self.txremote.take_sources_changed() {
            for id in self.hub.ids() {
                let h = self.hello_json(id);
                self.hub.send(id, text(&h));
            }
        }
        if self.txremote_list_at.elapsed() >= Duration::from_secs(600) {
            self.txremote_list_at = Instant::now();
            let map = self.map_url();
            for e in &self.service_list.ensembles {
                let codes: Vec<(u8, u8)> =
                    e.tii.iter().filter_map(|c| c.split_once('-').and_then(|(m, s)| Some((m.parse().ok()?, s.parse().ok()?)))).collect();
                if e.ecc != 0 && !codes.is_empty() {
                    self.txremote.want(&map, self.settings.server_map.enabled, e.ecc, e.eid, &codes);
                }
            }
        }
    }

    /// The TII view to the main receiver's listeners (the admins' own one).
    pub(super) fn broadcast_tii(&self) {
        match &self.tii_admin {
            Some(a) => {
                self.hub.broadcast(text(a), |c| c.on_main() && c.admin);
                self.hub.broadcast(text(&self.tii), |c| c.on_main() && !c.admin);
            }
            None => self.hub.broadcast_main(text(&self.tii)),
        }
    }

    /// The TII view for one client.
    pub(super) fn tii_for(&self, client: u64) -> &Value {
        match &self.tii_admin {
            Some(a) if self.hub.is_admin(client) => a,
            _ => &self.tii,
        }
    }

    /// After the GPS settings changed: the reading started anew.
    pub(super) fn gps_settings_changed(&mut self) {
        if let Some(tx) = self.commands_tx.clone() {
            self.gps.apply(&self.settings.gps, &tx);
        }
        self.tell_app();
    }

    /// What the Android app asks for (/desktop/app): the phone's GPS, and
    /// running on for others while the tunnel is on.
    pub(super) fn tell_app(&self) {
        crate::gps::set_app_wants(self.settings.gps.source == GpsSource::Phone, self.settings.tunnel.enabled)
    }
}
