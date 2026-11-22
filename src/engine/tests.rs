use chrono::TimeZone;
use serde_json::json;

use super::*;
use crate::model::{AdapterKind, DeviceRef};
use crate::script::{Action, AdaptValues};

const HOME: &str = include_str!("../../tests/fixtures/engine.rb");

/// An engine for the test home, with its HomeKit updates and a state
/// directory that is removed afterwards.
struct Harness {
    engine: Engine,
    updates: mpsc::UnboundedReceiver<Update>,
    dir: std::path::PathBuf,
}

impl Drop for Harness {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn harness(name: &str) -> Harness {
    let (script, model) = Script::load_str(HOME, "config.rb").unwrap();
    let dir = std::env::temp_dir().join(format!("knut-engine-{name}-{}", std::process::id()));
    let store = Store::open(&dir).unwrap();
    let (tx, updates) = mpsc::unbounded_channel();
    let engine = Engine::new(Arc::new(model), script, Adapters::none(), store, tx);
    Harness {
        engine,
        updates,
        dir,
    }
}

impl Harness {
    fn last_auto_update(&mut self) -> Option<bool> {
        let mut last = None;
        while let Ok(update) = self.updates.try_recv() {
            if let Update::Auto(auto) = update {
                last = Some(auto);
            }
        }
        last
    }

    async fn homekit(&mut self, path: &str, change: Change) {
        self.engine
            .handle_input(Input::Entity {
                path: path.into(),
                change,
            })
            .await;
    }

    /// The brightness of a light that is on, `None` while it is off.
    fn lit(&self, path: &str) -> Option<f64> {
        let state = self.engine.state(path);
        state.on.then_some(state.brightness)
    }
}

/// An `adapt` action, as a trigger block would ask for it.
fn adapt(targets: &[&str], values: AdaptValues) -> Vec<Action> {
    vec![Action::Adapt {
        targets: targets.iter().map(|target| target.to_string()).collect(),
        values,
    }]
}

fn need_and_brightness(need: f64, brightness: f64) -> AdaptValues {
    AdaptValues {
        need: Some(need),
        brightness: Some(brightness),
        ..Default::default()
    }
}

fn brightness(brightness: f64) -> AdaptValues {
    AdaptValues {
        brightness: Some(brightness),
        ..Default::default()
    }
}

/// A command a user gives, setting the value HomeKit shows.
fn value(value: f64) -> EntityCommand {
    EntityCommand {
        level: Some(Level::Value(value)),
        ..Default::default()
    }
}

#[tokio::test]
async fn brightness_overrides_and_off_on_resumes_auto() {
    let mut h = harness("override");
    assert!(h.engine.all_auto());

    h.homekit("Kitchen/Spots", Change::On(true)).await;
    assert!(
        h.engine.is_auto("Kitchen/Spots"),
        "switching on alone is not an override"
    );

    h.homekit("Kitchen/Spots", Change::Brightness(60.0)).await;
    assert!(!h.engine.is_auto("Kitchen/Spots"));
    assert_eq!(h.last_auto_update(), Some(false));
    assert_eq!(
        h.engine.state("Kitchen/spot2").brightness,
        30.0,
        "mapping applies to members"
    );

    h.homekit("Kitchen/Spots", Change::On(false)).await;
    assert!(
        !h.engine.is_auto("Kitchen/Spots"),
        "switching off alone keeps the override"
    );
    h.homekit("Kitchen/Spots", Change::On(true)).await;
    assert!(h.engine.is_auto("Kitchen/Spots"));
    assert_eq!(h.last_auto_update(), Some(true));
}

#[tokio::test]
async fn adapt_moves_only_auto_entities_and_is_used_when_switching_on() {
    let mut h = harness("adapt");
    let warmth = |kelvin| {
        let values = AdaptValues {
            kelvin: Some(kelvin),
            transition: Some(60.0),
            ..Default::default()
        };
        adapt(&["Kitchen/Spots", "Hallway/Light"], values)
    };

    h.homekit("Hallway/Light", Change::On(true)).await;
    h.homekit("Hallway/Light", Change::Kelvin(3000.0)).await;
    h.engine.execute(warmth(2400.0), Origin::Automation).await;
    assert_eq!(
        h.engine.state("Hallway/Light").kelvin,
        Some(3000.0),
        "overridden entity keeps its value"
    );
    assert!(
        !h.engine.state("Kitchen/Spots").on,
        "adapt does not switch anything on"
    );

    h.homekit("Kitchen/Spots", Change::On(true)).await;
    assert_eq!(
        h.engine.state("Kitchen/Spots").kelvin,
        Some(2400.0),
        "comes on at the current sun values"
    );
    h.engine.execute(warmth(4000.0), Origin::Automation).await;
    assert_eq!(h.engine.state("Kitchen/spot1").kelvin, Some(4000.0));
}

#[tokio::test]
async fn the_need_after_daylight_picks_the_stages_and_brightness_lights_them() {
    let mut h = harness("need");
    // Full sky, sun behind the south window: the kitchen gets 0.5 × 1.0 daylight.
    h.engine.sun = Some(sun::SunPosition {
        elevation: 30.0,
        azimuth: 0.0,
    });
    let both = |need, brightness| {
        let values = need_and_brightness(need, brightness);
        adapt(&["Kitchen/Spots", "Hallway/Light"], values)
    };
    let spots = |h: &Harness| (h.lit("Kitchen/spot1"), h.lit("Kitchen/spot2"));
    h.homekit("Kitchen/Spots", Change::On(true)).await;
    h.homekit("Hallway/Light", Change::On(true)).await;

    h.engine.execute(both(0.8, 70.0), Origin::Automation).await;
    assert_eq!(
        spots(&h),
        (None, Some(35.0)),
        "a need of 0.3 after daylight takes one stage, at the brightness through the mapping"
    );
    assert_eq!(
        h.engine.state("Kitchen/Spots").brightness,
        35.0,
        "HomeKit shows the mean over both spots"
    );
    assert_eq!(
        h.lit("Hallway/Light"),
        Some(70.0),
        "a light on its own takes the brightness"
    );

    h.engine.execute(both(0.3, 70.0), Origin::Automation).await;
    assert_eq!(
        spots(&h),
        (None, Some(35.0)),
        "daylight exceeds the need: the first stage stays on"
    );
    h.engine.execute(both(1.0, 70.0), Origin::Automation).await;
    assert_eq!(spots(&h), (Some(70.0), Some(35.0)));
    assert_eq!(h.engine.state("Kitchen/Spots").brightness, 70.0);

    h.engine.execute(both(1.0, 2.0), Origin::Automation).await;
    assert_eq!(h.lit("Hallway/Light"), Some(COMFORT_MINIMUM));
}

#[tokio::test]
async fn an_override_replaces_need_and_brightness() {
    let mut h = harness("override-level");
    let spots = |h: &Harness| (h.lit("Kitchen/spot1"), h.lit("Kitchen/spot2"));
    h.homekit("Kitchen/Spots", Change::On(true)).await;
    h.engine
        .execute(
            adapt(&["Kitchen/Spots"], need_and_brightness(1.0, 90.0)),
            Origin::Automation,
        )
        .await;

    h.homekit("Kitchen/Spots", Change::Brightness(40.0)).await;
    assert_eq!(
        spots(&h),
        (Some(40.0), Some(20.0)),
        "every stage on above 30"
    );
    assert_eq!(h.engine.state("Kitchen/Spots").brightness, 40.0);

    let later = |kelvin| {
        let values = AdaptValues {
            kelvin: Some(kelvin),
            ..need_and_brightness(0.2, 70.0)
        };
        adapt(&["Kitchen/Spots"], values)
    };
    h.engine.execute(later(2700.0), Origin::Automation).await;
    assert_eq!(
        spots(&h),
        (Some(40.0), Some(20.0)),
        "adapt leaves the brightness alone"
    );
    assert_eq!(
        h.engine.state("Kitchen/spot1").kelvin,
        Some(2700.0),
        "the colour temperature still follows adapt"
    );

    h.homekit("Kitchen/Spots", Change::Kelvin(3500.0)).await;
    h.engine.execute(later(2400.0), Origin::Automation).await;
    assert_eq!(
        h.engine.state("Kitchen/spot1").kelvin,
        Some(3500.0),
        "until the user sets it too"
    );
}

#[tokio::test]
async fn weather_scales_room_daylight() {
    let mut h = harness("weather");
    let (weather, factor) = watch::channel(0.4);
    h.engine.weather = Some(factor);
    // Clear-sky daylight 0.5, under clouds 0.5 × 0.4 = 0.2.
    h.engine.sun = Some(sun::SunPosition {
        elevation: 30.0,
        azimuth: 0.0,
    });
    h.homekit("Kitchen/Spots", Change::On(true)).await;

    let adapt_spots = adapt(&["Kitchen/Spots"], need_and_brightness(0.8, 70.0));
    h.engine
        .execute(adapt_spots.clone(), Origin::Automation)
        .await;
    assert_eq!(
        h.lit("Kitchen/spot1"),
        Some(70.0),
        "a need of 0.6 takes both stages"
    );

    weather.send(1.0).unwrap();
    h.engine.execute(adapt_spots, Origin::Automation).await;
    assert_eq!(h.lit("Kitchen/spot1"), None, "a clear sky leaves 0.3");
}

#[tokio::test]
async fn staging_follows_overrides_and_adapt() {
    let mut h = harness("staging");
    let lights = |h: &Harness| {
        (
            h.lit("Bathroom/a"),
            h.lit("Bathroom/b"),
            h.lit("Bathroom/c"),
        )
    };

    h.homekit("Bathroom/Light", Change::On(true)).await;
    assert_eq!(lights(&h), (Some(100.0), Some(100.0), Some(100.0)));

    h.homekit("Bathroom/Light", Change::Brightness(10.0)).await;
    assert_eq!(
        h.engine.state("Bathroom/Light").brightness,
        10.0,
        "HomeKit shows the value set"
    );
    assert_eq!(
        lights(&h),
        (None, Some(30.0), None),
        "a low override takes only the first stage"
    );

    h.homekit("Bathroom/Light", Change::On(false)).await;
    h.homekit("Bathroom/Light", Change::On(true)).await;
    assert!(h.engine.is_auto("Bathroom/Light"));
    let slowly = |need| {
        let values = AdaptValues {
            transition: Some(60.0),
            ..need_and_brightness(need, 80.0)
        };
        adapt(&["Bathroom/Light"], values)
    };
    h.engine.execute(slowly(0.5), Origin::Automation).await;
    assert_eq!(lights(&h), (Some(80.0), Some(80.0), Some(80.0)));
    h.engine.execute(slowly(0.26), Origin::Automation).await;
    assert_eq!(
        h.lit("Bathroom/a"),
        Some(80.0),
        "hysteresis keeps both stages while one would carry 78"
    );
    h.engine.execute(slowly(0.2), Origin::Automation).await;
    assert_eq!(lights(&h), (None, Some(80.0), None));
    let shown = h.engine.state("Bathroom/Light").brightness;
    assert!(
        (shown - 80.0 / 3.0).abs() < 1e-9,
        "HomeKit shows the mean over all three lights: {shown}"
    );
}

#[tokio::test]
async fn stage_changes_cross_fade() {
    let mut h = harness("cross-fade");
    h.homekit("Bathroom/Light", Change::Brightness(20.0)).await;

    let staged = h.engine.stage("Bathroom/Light", value(50.0));
    let lights = staged.lights.expect("the group is staged");
    assert_eq!(lights.on.len(), 3, "the second stage comes on");
    assert_eq!(staged.command.transition, Some(MIN_STAGE_TRANSITION));
    assert_eq!(staged.command.on, Some(true));

    let command = EntityCommand {
        transition: Some(60.0),
        ..value(45.0)
    };
    let staged = h.engine.stage("Bathroom/Light", command);
    let lights = staged.lights.expect("the group is staged");
    assert!(lights.off.is_empty());
    assert_eq!(
        staged.command.transition,
        Some(60.0),
        "longer transitions are kept"
    );

    let warmer = EntityCommand {
        kelvin: Some(2700.0),
        ..Default::default()
    };
    let staged = h.engine.stage("Bathroom/Light", warmer);
    let lights = staged.lights.expect("the group is staged");
    assert_eq!(
        (lights.on.len(), lights.off.len(), staged.command.brightness),
        (3, 0, None),
        "a command without a level keeps the stages"
    );

    let off = h.engine.stage("Bathroom/Light", EntityCommand::off());
    assert!(off.lights.is_none());
    assert!(
        !h.engine.active_stages.contains_key("Bathroom/Light"),
        "switching off forgets the stages"
    );
}

#[tokio::test]
async fn staging_blocks_pick_the_lights() {
    let mut h = harness("staging-block");
    h.homekit("Bathroom/Mirror", Change::On(true)).await;

    let mirror = |need| adapt(&["Bathroom/Mirror"], need_and_brightness(need, 60.0));
    h.engine.execute(mirror(0.3), Origin::Automation).await;
    assert_eq!(
        (h.lit("Bathroom/a"), h.lit("Bathroom/b")),
        (Some(60.0), None),
        "the block gets the need"
    );
    h.engine.execute(mirror(0.8), Origin::Automation).await;
    assert_eq!(
        (h.lit("Bathroom/a"), h.lit("Bathroom/b")),
        (Some(60.0), Some(60.0))
    );
    assert_eq!(
        h.engine.active_stages["Bathroom/Mirror"],
        ActiveStaging::Lights(vec!["Bathroom/a".into(), "Bathroom/b".into()])
    );

    h.homekit("Bathroom/Tub", Change::Brightness(30.0)).await;
    assert_eq!(
        (h.lit("Bathroom/b"), h.lit("Bathroom/c")),
        (Some(30.0), Some(30.0)),
        "a failing block lights everything"
    );
}

#[tokio::test]
async fn auto_switch_sets_every_entity() {
    let mut h = harness("switch");
    h.engine.handle_input(Input::AutoSwitch(false)).await;
    assert!(h.engine.store.state.auto.values().all(|auto| !auto));
    h.engine.handle_input(Input::AutoSwitch(true)).await;
    assert!(h.engine.all_auto());
    assert_eq!(h.last_auto_update(), Some(true));
}

#[tokio::test]
async fn scenes_override_or_keep_auto() {
    let mut h = harness("scenes");
    h.engine.handle_input(Input::Scene("Bright".into())).await;
    assert!(!h.engine.is_auto("Kitchen/Spots"));
    assert_eq!(h.engine.state("Kitchen/Spots").brightness, 90.0);

    h.engine.handle_input(Input::Scene("Morning".into())).await;
    assert!(
        h.engine.is_auto("Kitchen/Spots"),
        "auto scenes put their entities back into auto"
    );

    h.engine.handle_input(Input::Scene("Chain".into())).await;
    assert!(
        !h.engine.is_auto("Kitchen/Spots"),
        "nested scenes run with their own mode"
    );
}

#[tokio::test]
async fn device_events_fire_triggers_and_reports_update_groups() {
    let mut h = harness("events");
    let zigbee = |device: &str| DeviceRef {
        adapter: "z2m".into(),
        kind: AdapterKind::Zigbee,
        device: device.into(),
    };
    let motion = AdapterEvent::Device {
        device: zigbee("0x11"),
        event: "motion".into(),
        data: json!({"occupancy": true}),
    };
    h.engine.handle_adapter_event(motion).await;
    assert!(h.engine.state("Hallway/Light").on);

    let report = AdapterEvent::Light {
        device: zigbee("0x01"),
        report: LightReport {
            on: Some(true),
            brightness: Some(50.0),
            kelvin: None,
        },
    };
    h.engine.handle_adapter_event(report).await;
    assert!(
        h.engine.state("Kitchen/Spots").on,
        "a group is on while any member is"
    );
    assert!(
        h.engine.is_auto("Kitchen/Spots"),
        "device reports never change auto mode"
    );
}

#[tokio::test]
async fn light_switched_on_outside_knut_gets_auto_values() {
    let mut h = harness("switched-outside");
    let switched_on = |device: &str| AdapterEvent::Light {
        device: DeviceRef {
            adapter: "z2m".into(),
            kind: AdapterKind::Zigbee,
            device: device.into(),
        },
        report: LightReport {
            on: Some(true),
            brightness: Some(80.0),
            kelvin: Some(4000.0),
        },
    };
    let values = AdaptValues {
        brightness: Some(40.0),
        kelvin: Some(2400.0),
        transition: Some(60.0),
        ..Default::default()
    };
    h.engine
        .execute(adapt(&["Hallway/Light"], values), Origin::Automation)
        .await;
    h.engine
        .execute(
            adapt(&["Kitchen/Spots"], brightness(60.0)),
            Origin::Automation,
        )
        .await;

    h.engine.handle_adapter_event(switched_on("0x10")).await;
    let hallway = h.engine.state("Hallway/Light");
    assert_eq!(
        (hallway.brightness, hallway.kelvin),
        (40.0, Some(2400.0)),
        "its own adapt values, not where it came on"
    );

    h.engine.handle_adapter_event(switched_on("0x02")).await;
    assert_eq!(
        h.lit("Kitchen/spot2"),
        Some(30.0),
        "the group's brightness through the member's mapping"
    );
    assert_eq!(h.lit("Kitchen/spot1"), None, "other members stay off");

    h.engine.handle_adapter_event(switched_on("0x02")).await;
    assert_eq!(
        h.lit("Kitchen/spot2"),
        Some(80.0),
        "a report while on only records the state"
    );

    h.homekit("Hallway/Light", Change::Kelvin(3000.0)).await;
    h.homekit("Hallway/Light", Change::On(false)).await;
    h.engine.handle_adapter_event(switched_on("0x10")).await;
    let hallway = h.engine.state("Hallway/Light");
    assert_eq!(
        (hallway.brightness, hallway.kelvin),
        (80.0, Some(4000.0)),
        "an overridden light keeps what it came on with"
    );
    assert!(!h.engine.is_auto("Hallway/Light"));
}

fn zigbee_device(device: &str) -> DeviceRef {
    DeviceRef {
        adapter: "z2m".into(),
        kind: AdapterKind::Zigbee,
        device: device.into(),
    }
}

#[tokio::test]
async fn a_light_back_from_a_wall_switch_gets_auto_values() {
    let mut h = harness("wall-switch");
    let unavailable = AdapterEvent::Unavailable {
        device: zigbee_device("0x10"),
    };
    let powered_on = AdapterEvent::Light {
        device: zigbee_device("0x10"),
        report: LightReport {
            on: Some(true),
            brightness: Some(100.0),
            kelvin: Some(4000.0),
        },
    };
    h.engine
        .execute(
            adapt(&["Hallway/Light"], brightness(40.0)),
            Origin::Automation,
        )
        .await;
    h.homekit("Hallway/Light", Change::On(true)).await;

    h.engine.handle_adapter_event(unavailable).await;
    h.engine
        .execute(
            adapt(&["Hallway/Light"], brightness(70.0)),
            Origin::Automation,
        )
        .await;
    let hallway = h.engine.state("Hallway/Light");
    assert!(!hallway.available);
    assert_eq!(
        hallway.brightness, 40.0,
        "nothing is sent while unavailable"
    );

    h.engine.handle_adapter_event(powered_on).await;
    assert_eq!(
        h.lit("Hallway/Light"),
        Some(70.0),
        "on again after being unavailable counts as coming on"
    );
    assert!(h.engine.state("Hallway/Light").available);
}

#[tokio::test]
async fn a_group_is_unavailable_only_when_every_member_is() {
    let mut h = harness("unavailable-group");
    let unavailable = |device: &str| AdapterEvent::Unavailable {
        device: zigbee_device(device),
    };
    h.homekit("Kitchen/Spots", Change::On(true)).await;

    h.engine.handle_adapter_event(unavailable("0x01")).await;
    let spots = h.engine.state("Kitchen/Spots");
    assert!(spots.available && spots.on, "spot2 is still there and on");

    h.engine.handle_adapter_event(unavailable("0x02")).await;
    let spots = h.engine.state("Kitchen/Spots");
    assert!(!spots.available);
    assert!(!spots.on, "unavailable members do not count as on");
}

#[tokio::test]
async fn clock_triggers_fire_once_in_their_minute() {
    let mut h = harness("clock");
    let at = |h, m, s| Local.with_ymd_and_hms(2026, 10, 22, h, m, s).unwrap();
    h.engine.on_tick(at(6, 28, 0), at(6, 29, 0), false).await;
    assert!(!h.engine.state("Kitchen/Spots").on);
    h.engine.on_tick(at(6, 29, 0), at(6, 30, 0), false).await;
    assert!(h.engine.state("Kitchen/Spots").on);
    h.homekit("Kitchen/Spots", Change::On(false)).await;
    h.engine.on_tick(at(6, 30, 0), at(6, 31, 0), false).await;
    assert!(!h.engine.state("Kitchen/Spots").on, "fired only once");
}

#[test]
fn waits_until_the_next_minute() {
    let now = Local.with_ymd_and_hms(2026, 10, 22, 6, 29, 45).unwrap();
    assert_eq!(until_next_minute(now), std::time::Duration::from_secs(15));
}
