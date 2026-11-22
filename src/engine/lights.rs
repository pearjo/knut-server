//! Sending commands to the lights behind an entity, with staging.

use std::sync::Arc;

use chrono::Local;

use super::{ActiveStaging, Engine, EntityCommand, Level, MIN_STAGE_TRANSITION};
use crate::adapter::LightCommand;
use crate::control;
use crate::model::{Group, Staging};
use crate::script;

/// A command after staging, and which lights of a staged group it reaches.
#[derive(Debug)]
pub(super) struct StagedCommand {
    /// For a group: what each light that is on gets, before its mapping.
    pub command: LightCommand,
    /// `None` for lights, groups without staging and groups switching off.
    pub lights: Option<control::StagedLights>,
    /// The brightness the entity shows in HomeKit; `None` when unchanged.
    pub shown: Option<f64>,
}

impl Engine {
    /// For a staged group that stays on: picks the stages for `command`
    /// and remembers them. When the stages change, every light that is on
    /// gets brightness and colour temperature, and the change cross-fades.
    /// A command without a level keeps the stages that are on.
    pub(super) fn stage(&mut self, path: &str, command: EntityCommand) -> StagedCommand {
        let model = Arc::clone(&self.model);
        let staging = model
            .groups
            .get(path)
            .and_then(|group| Some((group, group.staging.as_ref()?)));
        let Some((group, staging)) = staging else {
            return unstaged(command);
        };
        if command.on == Some(false) {
            self.active_stages.remove(path);
            return unstaged(command);
        }

        let state = self.state(path);
        let previous = self.active_stages.get(path).cloned();
        let level = match (command.level, &previous) {
            (Some(level), _) => level,
            (None, Some(active)) => return keep_stages(command, staging, active),
            (None, None) => Level::Value(state.brightness),
        };
        let (active, lights) = match staging {
            Staging::Stages(stages) => by_stages(stages, level, previous.as_ref()),
            Staging::Custom { proc_id, line } => {
                let on = self.custom_staging(group, *proc_id, line, level);
                by_block(group, on, previous.as_ref())
            }
        };

        let members = group.members.len();
        let lit = lights.on.len();
        let light_command = LightCommand {
            on: command.on,
            brightness: Some(level.per_light(members, lit)),
            kelvin: command.kelvin,
            transition: command.transition,
        };
        let stages_changed = previous.as_ref() != Some(&active);
        let light_command = if stages_changed {
            cross_fade(light_command, state.kelvin)
        } else {
            light_command
        };
        self.active_stages.insert(path.to_string(), active);
        StagedCommand {
            command: light_command,
            lights: Some(lights),
            shown: Some(level.shown(members, lit)),
        }
    }

    /// The lights `group`'s staging block picks for `level`; all of them
    /// when the block fails. The block gets the need, 0–1: a value set by
    /// the user counts as its share of 100.
    fn custom_staging(
        &mut self,
        group: &Group,
        proc_id: usize,
        line: &str,
        level: Level,
    ) -> Vec<String> {
        let need = match level {
            Level::Value(value) => value / 100.0,
            Level::Auto { need, .. } => need,
        };
        let now = Local::now().timestamp();
        let picked = self
            .script
            .staging(proc_id, need, now)
            .map_err(|error| script::describe(&error))
            .and_then(|names| control::picked_lights(group, &names));
        picked.unwrap_or_else(|error| {
            log::error!("staging block at {line}: {error}; using all lights");
            all_lights(group)
        })
    }

    /// Sends `command` to the lights behind `path` and records the result.
    /// Unavailable lights are left out: they could not receive it, and they
    /// get the auto values when they report again.
    pub(super) async fn apply(&mut self, path: &str, command: EntityCommand) {
        if !self.state(path).available {
            return;
        }
        let StagedCommand {
            command,
            lights,
            shown,
        } = self.stage(path, command);
        let mut commands = control::commands_for(&self.model, path, &command, lights.as_ref());
        commands.retain(|light| self.state(&light.path).available);
        let entity_command = LightCommand {
            brightness: shown,
            ..command
        };
        self.update_state(path, |state| state.record(&entity_command));

        let mut touched_groups = Vec::new();
        for light in &commands {
            self.update_state(&light.path, |state| state.record(&light.command));
            if light.path != path {
                self.publish(&light.path);
            }
            let groups = self.groups_of_light.get(&light.path).cloned();
            touched_groups.extend(groups.unwrap_or_default());
        }
        self.publish(path);
        for group in touched_groups {
            if group != path {
                self.refresh_group(&group);
            }
        }
        control::send_all(&self.adapters, &commands).await;
    }
}

/// `command` for a light, a group without staging or a group switching
/// off: every light behind it gets the same brightness.
fn unstaged(command: EntityCommand) -> StagedCommand {
    let brightness = command.level.map(Level::brightness);
    StagedCommand {
        command: LightCommand {
            on: command.on,
            brightness,
            kelvin: command.kelvin,
            transition: command.transition,
        },
        lights: None,
        shown: brightness,
    }
}

/// `command` without a level for a staged group: it reaches the lights
/// that are on and switches none on or off.
fn keep_stages(command: EntityCommand, staging: &Staging, active: &ActiveStaging) -> StagedCommand {
    let on = match (staging, active) {
        (Staging::Stages(stages), ActiveStaging::Stages(count)) => stages[..*count].concat(),
        (_, ActiveStaging::Lights(lights)) => lights.clone(),
        // Stage counts only come from `stages`.
        (Staging::Custom { .. }, ActiveStaging::Stages(_)) => Vec::new(),
    };
    StagedCommand {
        command: LightCommand {
            on: command.on,
            brightness: None,
            kelvin: command.kelvin,
            transition: command.transition,
        },
        lights: Some(control::StagedLights {
            on,
            off: Vec::new(),
        }),
        shown: None,
    }
}

/// The leading stages for `level`, with hysteresis against the stages that
/// were on before. A value the user set switches stages earlier than a need.
fn by_stages(
    stages: &[Vec<String>],
    level: Level,
    previous: Option<&ActiveStaging>,
) -> (ActiveStaging, control::StagedLights) {
    let previous_count = match previous {
        Some(ActiveStaging::Stages(count)) => Some(*count),
        _ => None,
    };
    let (value, thresholds) = match level {
        Level::Value(value) => (value, control::VALUE_THRESHOLDS),
        Level::Auto { need, .. } => (need * 100.0, control::NEED_THRESHOLDS),
    };
    let count = control::stage_count(stages, value, previous_count, thresholds);
    (
        ActiveStaging::Stages(count),
        control::staged_lights(stages, count, previous_count),
    )
}

/// The lights a staging block picked (`on`); the ones lit before and not
/// picked again go off. Before the first pick every light counts as lit.
fn by_block(
    group: &Group,
    on: Vec<String>,
    previous: Option<&ActiveStaging>,
) -> (ActiveStaging, control::StagedLights) {
    let lit_before = match previous {
        Some(ActiveStaging::Lights(lights)) => lights.clone(),
        _ => all_lights(group),
    };
    let off = lit_before
        .into_iter()
        .filter(|light| !on.contains(light))
        .collect();
    (
        ActiveStaging::Lights(on.clone()),
        control::StagedLights { on, off },
    )
}

fn all_lights(group: &Group) -> Vec<String> {
    group
        .members
        .iter()
        .map(|member| member.light.clone())
        .collect()
}

/// `command` as a cross-fade for a stage change: every light that is on
/// gets the brightness and colour temperature, and the change takes at
/// least [`MIN_STAGE_TRANSITION`] seconds.
fn cross_fade(command: LightCommand, kelvin: Option<f64>) -> LightCommand {
    let transition = command.transition.unwrap_or(0.0);
    LightCommand {
        on: Some(true),
        kelvin: command.kelvin.or(kelvin),
        transition: Some(transition.max(MIN_STAGE_TRANSITION)),
        ..command
    }
}
