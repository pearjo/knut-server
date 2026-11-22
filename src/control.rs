//! Turning a command for a light or group into commands for the physical
//! lights behind it.

use anyhow::{bail, Result};

use crate::adapter::{Adapters, LightCommand};
use crate::model::{DeviceRef, Group, GroupMember, Light, Model};

/// When staging adds and drops a stage. Both are the brightness (0–100)
/// the lights that are on would need to carry the staged value: a stage is
/// added above `up` and dropped again only once the smaller set would stay
/// below `down`, so lights don't flicker at the threshold.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct StageThresholds {
    pub up: f64,
    pub down: f64,
}

/// In auto, the need picks the stages: the fewest stages whose lights can
/// carry it.
pub(crate) const NEED_THRESHOLDS: StageThresholds = StageThresholds {
    up: 95.0,
    down: 75.0,
};

/// For a value the user set, stages come on earlier, so every stage is on
/// from a value of 60 and only the brightness rises above it.
pub(crate) const VALUE_THRESHOLDS: StageThresholds = StageThresholds {
    up: 60.0,
    down: 45.0,
};

/// A command for one physical light.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct DeviceCommand {
    /// The light's `"Room/Entity"` path.
    pub path: String,
    pub device: DeviceRef,
    pub command: LightCommand,
}

/// Which members of a staged group a command reaches: `on` share the group's
/// brightness, `off` are switched off, any others are left alone.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct StagedLights {
    pub on: Vec<String>,
    pub off: Vec<String>,
}

/// How many leading `stages` carry `value` (0–100), switching at
/// `thresholds`. `active` is the count in use so far; without it the
/// fewest stages below `thresholds.up` are chosen. At least one stage is
/// always on.
pub(crate) fn stage_count(
    stages: &[Vec<String>],
    value: f64,
    active: Option<usize>,
    thresholds: StageThresholds,
) -> usize {
    let all_lights: usize = stages.iter().map(Vec::len).sum();
    let per_light = |count: usize| {
        let lit: usize = stages[..count].iter().map(Vec::len).sum();
        spread(value, all_lights, lit)
    };

    let mut count = active.unwrap_or(1).clamp(1, stages.len());
    while count < stages.len() && per_light(count) > thresholds.up {
        count += 1;
    }
    if active.is_some() {
        while count > 1 && per_light(count - 1) < thresholds.down {
            count -= 1;
        }
    }
    count
}

/// The brightness each light that is on gets for a group `value` the user
/// set: with `lit` of `members` lights on, each carries value · members /
/// lit, at most 100. With every light on, each gets `value`.
pub(crate) fn spread(value: f64, members: usize, lit: usize) -> f64 {
    (value * members as f64 / lit as f64).min(100.0)
}

/// The value a group shows in HomeKit: the mean brightness over all
/// `members`, with `lit` of them on at `brightness`. The inverse of
/// [`spread`], so a user who moves the slider starts where it is.
pub(crate) fn group_value(brightness: f64, members: usize, lit: usize) -> f64 {
    brightness * lit as f64 / members as f64
}

/// The lights of the first `count` stages, and those to switch off: the
/// stages just dropped from `previous`, or all others without it.
pub(crate) fn staged_lights(
    stages: &[Vec<String>],
    count: usize,
    previous: Option<usize>,
) -> StagedLights {
    let lit_before = previous.map_or(stages.len(), |previous| previous.max(count));
    StagedLights {
        on: stages[..count].concat(),
        off: stages[count..lit_before].concat(),
    }
}

/// The paths of the lights a staging block picked by name, in member order.
/// Every name must be a light of the group, and at least one must be given.
pub(crate) fn picked_lights(group: &Group, names: &[String]) -> Result<Vec<String>, String> {
    if names.is_empty() {
        return Err(format!(
            "staging block picked no lights of group {:?}",
            group.name
        ));
    }

    let room = group.path.rsplit_once('/').map_or("", |(room, _)| room);
    let paths: Vec<String> = names.iter().map(|name| format!("{room}/{name}")).collect();
    let is_member = |path: &String| group.members.iter().any(|member| &member.light == path);
    for (name, path) in names.iter().zip(&paths) {
        if !is_member(path) {
            return Err(format!(
                "staging block picked {name:?}, which is not a light of group {:?}",
                group.name
            ));
        }
    }

    let picked = group
        .members
        .iter()
        .filter(|member| paths.contains(&member.light))
        .map(|member| member.light.clone())
        .collect();
    Ok(picked)
}

/// Commands for every physical light behind `path`. For a group, the
/// command's brightness is what each light that `staged` turns on gets
/// (all members without it), passed through each member's brightness
/// mapping; switching off stays off.
pub(crate) fn commands_for(
    model: &Model,
    path: &str,
    command: &LightCommand,
    staged: Option<&StagedLights>,
) -> Vec<DeviceCommand> {
    if let Some(group) = model.groups.get(path) {
        return group_commands(model, group, command, staged);
    }
    match model.lights.get(path) {
        Some(light) => vec![device_command(light, command.clone())],
        None => Vec::new(),
    }
}

fn group_commands(
    model: &Model,
    group: &Group,
    command: &LightCommand,
    staged: Option<&StagedLights>,
) -> Vec<DeviceCommand> {
    let mut commands = Vec::new();
    for member in &group.members {
        let Some(light) = model.lights.get(&member.light) else {
            continue;
        };
        if let Some(light_command) = member_command(member, command, staged) {
            commands.push(device_command(light, light_command));
        }
    }
    commands
}

/// What one member of a group gets: off if staging switches it off, nothing
/// if staging leaves it alone, otherwise the command's brightness through
/// its mapping.
fn member_command(
    member: &GroupMember,
    command: &LightCommand,
    staged: Option<&StagedLights>,
) -> Option<LightCommand> {
    match staged {
        Some(staged) if staged.off.contains(&member.light) => Some(LightCommand {
            transition: command.transition,
            ..LightCommand::off()
        }),
        Some(staged) if !staged.on.contains(&member.light) => None,
        _ => {
            let brightness = command
                .brightness
                .map(|brightness| member.brightness_for(brightness));
            Some(LightCommand {
                brightness,
                ..command.clone()
            })
        }
    }
}

fn device_command(light: &Light, command: LightCommand) -> DeviceCommand {
    DeviceCommand {
        path: light.path.clone(),
        device: light.device.clone(),
        command,
    }
}

/// Sends commands to all lights at once, so a group changes together.
/// Returns the paths of the lights whose command failed.
pub(crate) async fn send_all(adapters: &Adapters, commands: &[DeviceCommand]) -> Vec<String> {
    let sends = commands.iter().map(|light| async move {
        match adapters.send(&light.device, &light.command).await {
            Ok(()) => None,
            Err(error) => {
                log::error!("{}: {error:#}", light.path);
                Some(light.path.clone())
            }
        }
    });
    let results = futures::future::join_all(sends).await;
    results.into_iter().flatten().collect()
}

/// Parses `knut set` values: `on`, `off`, a brightness like `40` or `40%`,
/// a colour temperature like `2700K`, and `transition=2` (seconds).
///
/// # Errors
///
/// Fails without values, and for a value that is none of these or out of
/// range.
pub(crate) fn parse_values(values: &[String]) -> Result<LightCommand> {
    if values.is_empty() {
        bail!(
            "expected a value: on, off, a brightness like 40%, or a colour temperature like 2700K"
        );
    }

    let mut command = LightCommand::default();
    for value in values {
        match parse_value(value)? {
            SetValue::On => command.on = Some(true),
            SetValue::Off => command.on = Some(false),
            SetValue::Brightness(brightness) => command.brightness = Some(brightness),
            SetValue::Kelvin(kelvin) => command.kelvin = Some(kelvin),
            SetValue::Transition(seconds) => command.transition = Some(seconds),
        }
    }

    // A brightness or colour temperature switches the light on, unless the
    // values also say off.
    if command.sets_level() && command.on != Some(false) {
        command.on = Some(true);
    }
    Ok(command)
}

/// One `knut set` value.
#[derive(Debug, Clone, Copy, PartialEq)]
enum SetValue {
    On,
    Off,
    /// Percent, above 0.
    Brightness(f64),
    Kelvin(f64),
    /// Seconds.
    Transition(f64),
}

fn parse_value(value: &str) -> Result<SetValue> {
    let value = value.trim();
    let lower = value.to_ascii_lowercase();
    if lower == "on" {
        return Ok(SetValue::On);
    }
    if lower == "off" {
        return Ok(SetValue::Off);
    }
    if let Some(seconds) = lower.strip_prefix("transition=") {
        let seconds = parse_number(seconds, value)?;
        return Ok(SetValue::Transition(seconds));
    }
    if let Some(kelvin) = lower.strip_suffix('k') {
        let kelvin = parse_number(kelvin, value)?;
        if !(1000.0..=10000.0).contains(&kelvin) {
            bail!("colour temperature {value} is outside 1000K–10000K");
        }
        return Ok(SetValue::Kelvin(kelvin));
    }

    let brightness = parse_number(lower.trim_end_matches('%'), value)?;
    if !(0.0..=100.0).contains(&brightness) {
        bail!("brightness {value} is outside 0–100");
    }
    if brightness == 0.0 {
        return Ok(SetValue::Off);
    }
    Ok(SetValue::Brightness(brightness))
}

fn parse_number(text: &str, original: &str) -> Result<f64> {
    match text.parse::<f64>() {
        Ok(number) if number.is_finite() => Ok(number),
        _ => bail!("cannot understand {original:?}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Staging;
    use crate::script::Script;

    fn values(values: &[&str]) -> Result<LightCommand> {
        let values: Vec<String> = values.iter().map(|value| value.to_string()).collect();
        parse_values(&values)
    }

    #[test]
    fn parses_set_values() -> Result<()> {
        assert_eq!(values(&["off"])?, LightCommand::off());
        assert_eq!(values(&["0%"])?, LightCommand::off());

        let command = values(&["40%", "2700K", "transition=2"])?;
        assert_eq!(command.on, Some(true));
        assert_eq!(command.brightness, Some(40.0));
        assert_eq!(command.kelvin, Some(2700.0));
        assert_eq!(command.transition, Some(2.0));

        assert!(values(&["bright"]).is_err());
        assert!(values(&["150"]).is_err());
        Ok(())
    }

    #[test]
    fn group_commands_apply_brightness_mapping() {
        let config = r#"
zigbee "z2m", mqtt: "mqtt://localhost"
room "Kitchen" do
  light "spot1", zigbee: "0x01"
  light "spot3", zigbee: "0x03"
  group "Spots", lights: [:spot1, :spot3] do
    map :spot3, brightness: ->(x) { x * 0.8 }
  end
end
"#;
        let (_, model) = Script::load_str(config, "config.rb").unwrap();
        let command = LightCommand {
            on: Some(true),
            brightness: Some(50.0),
            ..Default::default()
        };
        let commands = commands_for(&model, "Kitchen/Spots", &command, None);
        assert_eq!(commands.len(), 2);
        assert_eq!(commands[0].command.brightness, Some(50.0));
        assert_eq!(commands[1].command.brightness, Some(40.0));

        let off = LightCommand::off();
        assert!(commands_for(&model, "Kitchen/Spots", &off, None)
            .iter()
            .all(|light| light.command.brightness.is_none()));
    }

    fn stages(sizes: &[usize]) -> Vec<Vec<String>> {
        let mut light = 0;
        sizes
            .iter()
            .map(|size| {
                (0..*size)
                    .map(|_| {
                        light += 1;
                        format!("R/l{light}")
                    })
                    .collect()
            })
            .collect()
    }

    #[test]
    fn picks_the_fewest_stages_that_carry_the_value() {
        let one_then_two = stages(&[1, 2]);
        // One of three lights carries up to 95 / 3 ≈ 31.7.
        for (value, expected) in [(5.0, 1), (31.0, 1), (32.0, 2), (100.0, 2)] {
            assert_eq!(
                stage_count(&one_then_two, value, None, NEED_THRESHOLDS),
                expected,
                "value {value}"
            );
        }
        let three = stages(&[1, 1, 1]);
        for (value, expected) in [(30.0, 1), (40.0, 2), (63.0, 2), (64.0, 3)] {
            assert_eq!(
                stage_count(&three, value, None, NEED_THRESHOLDS),
                expected,
                "value {value}"
            );
        }
    }

    #[test]
    fn a_value_set_by_the_user_has_every_stage_on_from_60() {
        let one_then_two = stages(&[1, 2]);
        // One of three lights carries up to 60 / 3 = 20.
        for (value, expected) in [(5.0, 1), (20.0, 1), (21.0, 2), (60.0, 2), (100.0, 2)] {
            assert_eq!(
                stage_count(&one_then_two, value, None, VALUE_THRESHOLDS),
                expected,
                "value {value}"
            );
        }
        let three = stages(&[1, 1, 1]);
        for (value, expected) in [(15.0, 1), (25.0, 2), (40.0, 2), (41.0, 3), (60.0, 3)] {
            assert_eq!(
                stage_count(&three, value, None, VALUE_THRESHOLDS),
                expected,
                "value {value}"
            );
        }
    }

    #[test]
    fn staging_has_hysteresis() {
        let one_then_two = stages(&[1, 2]);
        // Up above 95 per light (value 31.7), down below 75 on the smaller set (value 25).
        let mut active = None;
        let mut sequence = Vec::new();
        for value in [20.0, 31.0, 32.0, 30.0, 26.0, 25.0, 24.9, 30.0, 31.0, 32.0] {
            let count = stage_count(&one_then_two, value, active, NEED_THRESHOLDS);
            active = Some(count);
            sequence.push(count);
        }
        assert_eq!(sequence, [1, 1, 2, 2, 2, 2, 1, 1, 1, 2]);
    }

    #[test]
    fn the_group_value_is_the_inverse_of_the_spread() {
        assert_eq!(spread(20.0, 3, 1), 60.0);
        assert_eq!(spread(50.0, 3, 1), 100.0, "capped at 100");
        assert_eq!(spread(70.0, 3, 3), 70.0, "every light on");
        assert_eq!(group_value(60.0, 3, 1), 20.0);
        assert_eq!(group_value(80.0, 4, 4), 80.0);
    }

    #[test]
    fn staged_lights_only_switch_off_what_was_on() {
        let all = stages(&[1, 2, 1]);
        let names = |names: &[&str]| names.iter().map(|n| format!("R/{n}")).collect::<Vec<_>>();
        assert_eq!(
            staged_lights(&all, 1, None),
            StagedLights {
                on: names(&["l1"]),
                off: names(&["l2", "l3", "l4"])
            }
        );
        assert_eq!(
            staged_lights(&all, 1, Some(2)),
            StagedLights {
                on: names(&["l1"]),
                off: names(&["l2", "l3"])
            }
        );
        assert_eq!(
            staged_lights(&all, 2, Some(1)),
            StagedLights {
                on: names(&["l1", "l2", "l3"]),
                off: vec![]
            }
        );
    }

    #[test]
    fn picked_lights_must_belong_to_the_group() {
        let config = r#"
zigbee "z2m", mqtt: "mqtt://x"
room "A" do
  light "a", zigbee: "1"
  light "b", zigbee: "2"
  group "G", lights: [:a, :b]
end
"#;
        let (_, model) = Script::load_str(config, "config.rb").unwrap();
        let group = &model.groups["A/G"];
        let names = |names: &[&str]| names.iter().map(|n| n.to_string()).collect::<Vec<_>>();
        assert_eq!(
            picked_lights(group, &names(&["b", "a"])),
            Ok(vec!["A/a".into(), "A/b".into()]),
            "member order"
        );
        assert_eq!(
            picked_lights(group, &names(&["c"])),
            Err("staging block picked \"c\", which is not a light of group \"G\"".into())
        );
        assert_eq!(
            picked_lights(group, &[]),
            Err("staging block picked no lights of group \"G\"".into())
        );
    }

    #[test]
    fn staged_lights_get_the_brightness_before_the_mapping() {
        let config = r#"
zigbee "z2m", mqtt: "mqtt://localhost"
room "Kitchen" do
  light "spot1", zigbee: "0x01"
  light "spot2", zigbee: "0x02"
  light "spot3", zigbee: "0x03"
  group "Spots", lights: [:spot1, :spot2, :spot3] do
    stages [:spot2], [:spot1, :spot3]
    map :spot2, brightness: ->(x) { x / 2 }
  end
end
"#;
        let (_, model) = Script::load_str(config, "config.rb").unwrap();
        let Some(Staging::Stages(stages)) = model.groups["Kitchen/Spots"].staging.clone() else {
            panic!("staged group")
        };
        let brightness_of = |brightness: f64, count: usize| {
            let command = LightCommand {
                on: Some(true),
                brightness: Some(brightness),
                ..Default::default()
            };
            let staged = staged_lights(&stages, count, None);
            commands_for(&model, "Kitchen/Spots", &command, Some(&staged))
                .into_iter()
                .map(|light| {
                    (
                        light.path.rsplit('/').next().unwrap().to_string(),
                        light.command.on,
                        light.command.brightness,
                    )
                })
                .collect::<Vec<_>>()
        };
        let on = |name: &str, brightness| (name.to_string(), Some(true), Some(brightness));
        let off = |name: &str| (name.to_string(), Some(false), None);
        // spot2's mapping halves what it gets.
        assert_eq!(
            brightness_of(60.0, 1),
            [off("spot1"), on("spot2", 30.0), off("spot3")]
        );
        assert_eq!(
            brightness_of(60.0, 2),
            [on("spot1", 60.0), on("spot2", 30.0), on("spot3", 60.0)]
        );
    }
}
