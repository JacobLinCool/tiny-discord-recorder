//! Track + SSRC→user mapping with **epochs**.
//!
//! An RTP SSRC is not a Discord user id. We learn the binding from voice-WS
//! `Speaking` events and main-gateway voice states. Because Discord may reuse an
//! SSRC for a different user, or hand a user a new SSRC after a reconnect, every
//! (re)binding starts a fresh **epoch** and a brand-new `track_id`. A subscriber
//! streaming the old track sees its logical stream end; a new track is created
//! for the new binding. Audio therefore can never be attributed to the wrong
//! person.
//!
//! All storage is fixed-size (`MAX_TRACKS` slots, linear scan); there is no
//! HashMap and nothing grows with call duration.

use crate::limits::MAX_TRACKS;
use serde::Serialize;

/// Identity fields cached for a user *in the current channel only*.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Identity {
    pub username: Option<String>,
    pub global_name: Option<String>,
    pub guild_nick: Option<String>,
}

impl Identity {
    /// `guild_nick` → `global_name` → `username` → `id` fallback chain.
    pub fn display_name(&self, user_id: u64) -> String {
        self.guild_nick
            .as_ref()
            .or(self.global_name.as_ref())
            .or(self.username.as_ref())
            .cloned()
            .unwrap_or_else(|| user_id.to_string())
    }
}

#[derive(Debug, Clone)]
pub struct Track {
    pub track_id: u64,
    pub ssrc: u32,
    pub epoch: u32,
    pub user_id: Option<u64>,
    pub identity: Identity,
    pub speaking: bool,
    pub started_at_ms: u64,
    pub last_packet_at_ms: u64,
    pub packets: u64,
    pub dropped: u64,
}

impl Track {
    pub fn display_name(&self) -> Option<String> {
        self.user_id.map(|id| self.identity.display_name(id))
    }
}

/// JSON DTO for `GET /v1/tracks/{id}`.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct TrackView {
    pub track_id: String,
    pub user_id: Option<String>,
    pub username: Option<String>,
    pub global_name: Option<String>,
    pub guild_nick: Option<String>,
    pub display_name: String,
    pub ssrc: u32,
    pub epoch: u32,
    pub speaking: bool,
    pub started_at_ms: u64,
    pub last_packet_at_ms: u64,
    pub codec: &'static str,
    pub sample_rate: u32,
    pub channels: u8,
    pub stream_url: String,
}

impl Track {
    pub fn view(&self) -> TrackView {
        let display_name = match self.user_id {
            Some(id) => self.identity.display_name(id),
            None => format!("ssrc:{}", self.ssrc),
        };
        TrackView {
            track_id: self.track_id.to_string(),
            user_id: self.user_id.map(|u| u.to_string()),
            username: self.identity.username.clone(),
            global_name: self.identity.global_name.clone(),
            guild_nick: self.identity.guild_nick.clone(),
            display_name,
            ssrc: self.ssrc,
            epoch: self.epoch,
            speaking: self.speaking,
            started_at_ms: self.started_at_ms,
            last_packet_at_ms: self.last_packet_at_ms,
            codec: "opus",
            sample_rate: 48_000,
            channels: 1,
            stream_url: format!("/v1/tracks/{}/stream", self.track_id),
        }
    }
}

/// Fixed-capacity track table. No allocation grows with time.
pub struct TrackRegistry {
    slots: [Option<Track>; MAX_TRACKS],
    next_track_id: u64,
    /// Tracks rejected because all slots were occupied.
    rejected: u64,
}

impl Default for TrackRegistry {
    fn default() -> Self {
        Self::new()
    }
}

/// Outcome of feeding an RTP packet's SSRC into the registry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RtpRouting {
    /// Route the packet to this track id.
    Track(u64),
    /// No slot available; drop the packet.
    Rejected,
}

impl TrackRegistry {
    pub fn new() -> Self {
        TrackRegistry {
            slots: core::array::from_fn(|_| None),
            next_track_id: 1,
            rejected: 0,
        }
    }

    pub fn rejected(&self) -> u64 {
        self.rejected
    }

    pub fn active_count(&self) -> usize {
        self.slots.iter().filter(|s| s.is_some()).count()
    }

    pub fn iter(&self) -> impl Iterator<Item = &Track> {
        self.slots.iter().filter_map(|s| s.as_ref())
    }

    pub fn get(&self, track_id: u64) -> Option<&Track> {
        self.iter().find(|t| t.track_id == track_id)
    }

    fn find_slot_by_ssrc(&self, ssrc: u32) -> Option<usize> {
        self.slots
            .iter()
            .position(|s| s.as_ref().is_some_and(|t| t.ssrc == ssrc))
    }

    fn find_free_slot(&self) -> Option<usize> {
        self.slots.iter().position(|s| s.is_none())
    }

    fn alloc_track(&mut self, slot: usize, ssrc: u32, epoch: u32, now_ms: u64) -> u64 {
        let id = self.next_track_id;
        self.next_track_id += 1;
        self.slots[slot] = Some(Track {
            track_id: id,
            ssrc,
            epoch,
            user_id: None,
            identity: Identity::default(),
            speaking: false,
            started_at_ms: now_ms,
            last_packet_at_ms: now_ms,
            packets: 0,
            dropped: 0,
        });
        id
    }

    /// Route an incoming RTP packet by SSRC, creating a track for a new SSRC if
    /// a slot is free. Updates liveness counters.
    pub fn route_rtp(&mut self, ssrc: u32, now_ms: u64) -> RtpRouting {
        if let Some(slot) = self.find_slot_by_ssrc(ssrc) {
            let t = self.slots[slot].as_mut().unwrap();
            t.last_packet_at_ms = now_ms;
            t.packets += 1;
            return RtpRouting::Track(t.track_id);
        }
        match self.find_free_slot() {
            Some(slot) => {
                let id = self.alloc_track(slot, ssrc, 0, now_ms);
                let t = self.slots[slot].as_mut().unwrap();
                t.last_packet_at_ms = now_ms;
                t.packets += 1;
                RtpRouting::Track(id)
            }
            None => {
                self.rejected = self.rejected.saturating_add(1);
                RtpRouting::Rejected
            }
        }
    }

    /// Apply a voice-WS `Speaking` event binding `ssrc` to `user_id`.
    ///
    /// Returns the track id now associated with the SSRC, or `None` if no slot
    /// was free to create one. Epoch rules:
    /// * SSRC reused for a *different* user → new epoch on a fresh track.
    /// * The same user re-announced on a *new* SSRC → its old track is expired
    ///   and a new track is created with `epoch + 1`.
    pub fn bind_speaking(
        &mut self,
        ssrc: u32,
        user_id: u64,
        speaking: bool,
        now_ms: u64,
    ) -> Option<u64> {
        // Case A: SSRC already has a track.
        if let Some(slot) = self.find_slot_by_ssrc(ssrc) {
            let existing_user = self.slots[slot].as_ref().unwrap().user_id;
            match existing_user {
                Some(u) if u == user_id => {
                    let t = self.slots[slot].as_mut().unwrap();
                    t.speaking = speaking;
                    return Some(t.track_id);
                }
                Some(_) => {
                    // SSRC reused for a different user -> new epoch, fresh track.
                    let prev_epoch = self.slots[slot].as_ref().unwrap().epoch;
                    self.slots[slot] = None;
                    let id = self.alloc_track(slot, ssrc, prev_epoch + 1, now_ms);
                    let t = self.slots[slot].as_mut().unwrap();
                    t.user_id = Some(user_id);
                    t.speaking = speaking;
                    return Some(id);
                }
                None => {
                    // Unidentified track adopts this user.
                    // But first check the user isn't already on another SSRC.
                    if let Some(other) = self.user_slot_excluding(user_id, slot) {
                        let prev_epoch = self.slots[other].as_ref().unwrap().epoch;
                        self.slots[other] = None;
                        let t = self.slots[slot].as_mut().unwrap();
                        t.epoch = prev_epoch + 1;
                    }
                    let t = self.slots[slot].as_mut().unwrap();
                    t.user_id = Some(user_id);
                    t.speaking = speaking;
                    return Some(t.track_id);
                }
            }
        }

        // Case B: user already on a different SSRC -> they moved SSRC.
        if let Some(slot) = self.user_slot(user_id) {
            let prev_epoch = self.slots[slot].as_ref().unwrap().epoch;
            self.slots[slot] = None;
            let id = self.alloc_track(slot, ssrc, prev_epoch + 1, now_ms);
            let t = self.slots[slot].as_mut().unwrap();
            t.user_id = Some(user_id);
            t.speaking = speaking;
            return Some(id);
        }

        // Case C: brand new SSRC and user.
        let slot = self.find_free_slot()?;
        let id = self.alloc_track(slot, ssrc, 0, now_ms);
        let t = self.slots[slot].as_mut().unwrap();
        t.user_id = Some(user_id);
        t.speaking = speaking;
        Some(id)
    }

    fn user_slot(&self, user_id: u64) -> Option<usize> {
        self.slots
            .iter()
            .position(|s| s.as_ref().is_some_and(|t| t.user_id == Some(user_id)))
    }

    fn user_slot_excluding(&self, user_id: u64, exclude: usize) -> Option<usize> {
        self.slots.iter().enumerate().position(|(i, s)| {
            i != exclude && s.as_ref().is_some_and(|t| t.user_id == Some(user_id))
        })
    }

    /// Update identity for a user from a VOICE_STATE_UPDATE / member object.
    /// Applies to whichever track currently holds that user (current channel
    /// only — we never cache the whole guild).
    pub fn update_identity(&mut self, user_id: u64, identity: Identity) {
        if let Some(slot) = self.user_slot(user_id) {
            self.slots[slot].as_mut().unwrap().identity = identity;
        }
    }

    /// Set the speaking flag for an SSRC without changing bindings.
    pub fn set_speaking(&mut self, ssrc: u32, speaking: bool) {
        if let Some(slot) = self.find_slot_by_ssrc(ssrc) {
            self.slots[slot].as_mut().unwrap().speaking = speaking;
        }
    }

    /// Remove a track (e.g. user left the channel).
    pub fn remove_user(&mut self, user_id: u64) {
        if let Some(slot) = self.user_slot(user_id) {
            self.slots[slot] = None;
        }
    }

    /// Drop tracks that have been silent for longer than `max_idle_ms`.
    pub fn expire_idle(&mut self, now_ms: u64, max_idle_ms: u64) {
        for s in self.slots.iter_mut() {
            if let Some(t) = s {
                if now_ms.saturating_sub(t.last_packet_at_ms) > max_idle_ms {
                    *s = None;
                }
            }
        }
    }

    /// On voice reconnect/failover, SSRCs may be reassigned, so clear all tracks
    /// to avoid cross-wiring. Identity caches held elsewhere may persist.
    pub fn reset_for_reconnect(&mut self) {
        for s in self.slots.iter_mut() {
            *s = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_name_fallback_chain() {
        let mut id = Identity::default();
        assert_eq!(id.display_name(42), "42");
        id.username = Some("user".into());
        assert_eq!(id.display_name(42), "user");
        id.global_name = Some("Global".into());
        assert_eq!(id.display_name(42), "Global");
        id.guild_nick = Some("Nick".into());
        assert_eq!(id.display_name(42), "Nick");
    }

    #[test]
    fn rtp_creates_track_then_routes_stably() {
        let mut r = TrackRegistry::new();
        let a = r.route_rtp(1111, 0);
        let b = r.route_rtp(1111, 20);
        assert_eq!(a, b);
        assert_eq!(r.active_count(), 1);
    }

    #[test]
    fn capacity_rejects_extra_ssrcs() {
        let mut r = TrackRegistry::new();
        for i in 0..MAX_TRACKS as u32 {
            assert!(matches!(r.route_rtp(1000 + i, 0), RtpRouting::Track(_)));
        }
        assert_eq!(r.route_rtp(9999, 0), RtpRouting::Rejected);
        assert_eq!(r.rejected(), 1);
    }

    #[test]
    fn speaking_binds_user_to_ssrc() {
        let mut r = TrackRegistry::new();
        let tid = r.bind_speaking(5000, 42, true, 0).unwrap();
        let t = r.get(tid).unwrap();
        assert_eq!(t.user_id, Some(42));
        assert_eq!(t.ssrc, 5000);
        assert_eq!(t.epoch, 0);
        assert!(t.speaking);
    }

    #[test]
    fn ssrc_reuse_for_different_user_bumps_epoch_and_track() {
        let mut r = TrackRegistry::new();
        let t1 = r.bind_speaking(5000, 42, true, 0).unwrap();
        // Same SSRC now claimed by a different user.
        let t2 = r.bind_speaking(5000, 99, true, 100).unwrap();
        assert_ne!(t1, t2, "different user on same SSRC must be a new track");
        let track = r.get(t2).unwrap();
        assert_eq!(track.user_id, Some(99));
        assert_eq!(track.epoch, 1, "epoch bumped to avoid cross-wiring");
        assert!(r.get(t1).is_none(), "old track expired");
        assert_eq!(r.active_count(), 1);
    }

    #[test]
    fn same_user_new_ssrc_bumps_epoch() {
        let mut r = TrackRegistry::new();
        let t1 = r.bind_speaking(5000, 42, true, 0).unwrap();
        let e1 = r.get(t1).unwrap().epoch;
        // User reappears on a new SSRC (e.g. after their client reconnected).
        let t2 = r.bind_speaking(6000, 42, true, 100).unwrap();
        assert_ne!(t1, t2);
        let track = r.get(t2).unwrap();
        assert_eq!(track.ssrc, 6000);
        assert_eq!(track.epoch, e1 + 1);
        assert!(r.get(t1).is_none());
    }

    #[test]
    fn unidentified_rtp_track_adopts_user_on_speaking() {
        let mut r = TrackRegistry::new();
        // RTP arrives before we know who it is.
        let RtpRouting::Track(tid) = r.route_rtp(7777, 0) else {
            panic!()
        };
        assert!(r.get(tid).unwrap().user_id.is_none());
        // Speaking event identifies the SSRC.
        let bound = r.bind_speaking(7777, 123, true, 5).unwrap();
        assert_eq!(bound, tid, "identity attaches to the existing track");
        assert_eq!(r.get(tid).unwrap().user_id, Some(123));
        assert_eq!(r.get(tid).unwrap().epoch, 0);
    }

    #[test]
    fn identity_update_and_view() {
        let mut r = TrackRegistry::new();
        let tid = r.bind_speaking(5000, 42, true, 0).unwrap();
        r.update_identity(
            42,
            Identity {
                username: Some("alice".into()),
                global_name: Some("Alice".into()),
                guild_nick: Some("AliceNick".into()),
            },
        );
        let v = r.get(tid).unwrap().view();
        assert_eq!(v.display_name, "AliceNick");
        assert_eq!(v.user_id.as_deref(), Some("42"));
        assert_eq!(v.stream_url, format!("/v1/tracks/{tid}/stream"));
        assert_eq!(v.codec, "opus");
        assert_eq!(v.sample_rate, 48_000);
    }

    #[test]
    fn reconnect_clears_tracks() {
        let mut r = TrackRegistry::new();
        r.bind_speaking(5000, 42, true, 0);
        r.bind_speaking(6000, 43, true, 0);
        assert_eq!(r.active_count(), 2);
        r.reset_for_reconnect();
        assert_eq!(r.active_count(), 0);
    }

    #[test]
    fn idle_tracks_expire() {
        let mut r = TrackRegistry::new();
        r.route_rtp(5000, 0);
        r.expire_idle(10_000, 5_000);
        assert_eq!(r.active_count(), 0);
    }
}
