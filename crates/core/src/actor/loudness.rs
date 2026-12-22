use super::*;
use crate::contract::{DevicePower, DeviceThermal, LoudnessPolicy};
use crate::loudness_scheduler::{Control, Playback};

#[derive(PartialEq, Eq)]
pub(super) struct PlaybackKey {
    revision: crate::contract::QueueRevision,
    entry: Option<EntryId>,
    playing: bool,
    paused: bool,
    shuffle: bool,
    repeat: RepeatMode,
}

impl Actor {
    pub(super) fn baseline_loudness(&mut self) {
        self.workers.awaiting_startup_scan = false;
        self.workers.loudness.library_changed();
    }

    pub(super) fn tell_loudness(&mut self) {
        let queue = &self.playback.queue;
        let key = PlaybackKey {
            revision: queue.revision(),
            entry: queue.current(),
            playing: self.playback.state == PlayState::Playing
                && self.engine.is_active()
                && !self.engine.is_paused()
                && self
                    .playback
                    .playing
                    .as_ref()
                    .and_then(|p| self.playback.instances.get(&p.instance))
                    .is_some_and(|instance| instance.start_announced),
            paused: self.playback.state == PlayState::Paused,
            shuffle: queue.shuffle(),
            repeat: queue.repeat(),
        };
        let previous = self.workers.loudness_playback.as_ref();
        if previous == Some(&key) {
            return;
        }
        let order_changed = previous.is_none_or(|old| {
            old.revision != key.revision
                || old.entry != key.entry
                || old.shuffle != key.shuffle
                || old.repeat != key.repeat
        });
        self.workers.loudness.playback(Playback {
            current: (self.playback.state != PlayState::Stopped)
                .then(|| self.current_track().map(|t| t.id))
                .flatten(),
            upcoming: order_changed.then(|| queue.upcoming_tracks()),
            playing: key.playing,
            paused: key.paused,
        });
        self.workers.loudness_playback = Some(key);
    }

    pub(super) fn set_loudness_policy(
        &mut self,
        policy: LoudnessPolicy,
    ) -> Result<bool, ContractError> {
        if policy == LoudnessPolicy::Unknown {
            return Err(
                ContractError::unknown_variant("loudness policy").with_field("command.policy")
            );
        }
        if self.audio.loudness_policy == policy {
            if !self.audio.loudness_policy_selected {
                self.audio.loudness_policy_selected = true;
                self.persistence.dirty = true;
            }
            return Ok(false);
        }
        self.workers.loudness.control(Control::Policy(policy))?;
        if policy == LoudnessPolicy::Off {
            self.engine.stop_loudness_tap();
        }
        self.audio.loudness_policy = policy;
        self.audio.loudness_policy_selected = true;
        self.audio_changed();
        Ok(true)
    }

    pub(super) fn set_device_conditions(
        &mut self,
        power: DevicePower,
        thermal: DeviceThermal,
    ) -> Result<bool, ContractError> {
        let field = match (power, thermal) {
            (DevicePower::Unknown, _) => Some("command.power"),
            (_, DeviceThermal::Unknown) => Some("command.thermal"),
            _ => None,
        };
        if let Some(field) = field {
            return Err(ContractError::unknown_variant("device conditions").with_field(field));
        }
        if self.catalog.supports_loudness_scan() {
            self.workers
                .loudness
                .control(Control::Device(power, thermal))
        } else {
            Ok(false)
        }
    }

    pub(super) fn manual_loudness(&mut self, command: Control) -> Result<bool, ContractError> {
        if !self.catalog.supports_loudness_scan() {
            return Err(crate::catalog::not_supported("loudness queue"));
        }
        self.tell_loudness();
        self.workers.loudness.control(command)
    }
}
