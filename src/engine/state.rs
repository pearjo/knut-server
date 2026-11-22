//! The engine's bookkeeping: entity state, auto flags, and what HomeKit and
//! scripts are told about them.

use serde_json::{json, Value};

use super::{Engine, EntityCommand, EntityState, Update};

impl Engine {
    pub(super) fn state(&self, path: &str) -> EntityState {
        self.states.get(path).cloned().unwrap_or_default()
    }

    pub(super) fn update_state(&mut self, path: &str, change: impl FnOnce(&mut EntityState)) {
        change(self.states.entry(path.to_string()).or_default());
    }

    /// A group shows on while any available member is on, and is available
    /// while any member is.
    pub(super) fn refresh_group(&mut self, group: &str) {
        let Some(found) = self.model.groups.get(group) else {
            return;
        };
        let members: Vec<EntityState> = found
            .members
            .iter()
            .map(|member| self.state(&member.light))
            .collect();
        let any_on = members.iter().any(|member| member.available && member.on);
        let any_available = members.iter().any(|member| member.available);

        let state = self.state(group);
        let unchanged = state.on == any_on && state.available == any_available;
        if !unchanged {
            self.update_state(group, |state| {
                state.on = any_on;
                state.available = any_available;
            });
            self.publish(group);
        }
    }

    /// Refreshes every group `light` belongs to.
    pub(super) fn refresh_groups_of(&mut self, light: &str) {
        let groups = self.groups_of_light.get(light).cloned().unwrap_or_default();
        for group in groups {
            self.refresh_group(&group);
        }
    }

    /// Entities without an auto flag (hidden lights) always follow `adapt`.
    pub(super) fn is_auto(&self, path: &str) -> bool {
        self.store.state.auto.get(path).copied().unwrap_or(true)
    }

    /// What the last `adapt` asked of `path`; nothing while it is overridden.
    pub(super) fn auto_values(&self, path: &str) -> EntityCommand {
        if !self.is_auto(path) {
            return EntityCommand::default();
        }
        let target = self.auto_targets.get(path).copied().unwrap_or_default();
        EntityCommand {
            level: target.level(),
            kelvin: target.kelvin,
            ..Default::default()
        }
    }

    /// Takes `path` out of auto because the user set its brightness, its
    /// colour temperature (`sets_kelvin`) or both. A colour temperature the
    /// user did not set keeps following `adapt`, unless it was overridden
    /// before.
    pub(super) fn override_level(&mut self, path: &str, sets_kelvin: bool) {
        if !self.exposed.contains(path) {
            return;
        }
        if sets_kelvin {
            self.kelvin_follows_auto.remove(path);
        } else if self.is_auto(path) {
            self.kelvin_follows_auto.insert(path.to_string());
        }
        self.set_auto(path, false);
    }

    pub(super) fn set_auto(&mut self, path: &str, auto: bool) {
        if !self.exposed.contains(path) {
            return;
        }
        if auto {
            self.kelvin_follows_auto.remove(path);
        }
        let was_all_auto = self.all_auto();
        let previous = self.store.state.auto.insert(path.to_string(), auto);
        if previous == Some(auto) {
            return;
        }

        log::info!("{path}: {}", if auto { "auto" } else { "overridden" });
        self.store_dirty = true;
        if was_all_auto != self.all_auto() {
            self.send_update(Update::Auto(self.all_auto()));
        }
    }

    /// Shows the state of `path` in HomeKit, if HomeKit shows the entity.
    pub(super) fn publish(&self, path: &str) {
        if self.exposed.contains(path) {
            self.send_update(Update::Entity {
                path: path.to_string(),
                state: self.state(path),
            });
        }
    }

    fn send_update(&self, update: Update) {
        // Fails only while the daemon shuts down.
        let _ = self.updates.send(update);
    }

    pub(super) fn publish_all(&self) {
        for path in &self.exposed {
            self.publish(path);
        }
        self.send_update(Update::Auto(self.all_auto()));
    }

    /// Entity state for `state(path)` in scripts.
    pub(super) fn snapshot(&self) -> Value {
        let entries = self.states.iter().map(|(path, state)| {
            let fields = json!({
                "on": state.on,
                "brightness": state.brightness,
                "kelvin": state.kelvin,
                "auto": self.is_auto(path),
            });
            (path.clone(), fields)
        });
        Value::Object(entries.collect())
    }

    pub(super) fn save_if_dirty(&mut self) {
        if self.store_dirty {
            match self.store.save() {
                Ok(()) => self.store_dirty = false,
                Err(error) => log::error!("{error:#}"),
            }
        }
    }
}
