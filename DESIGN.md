# Knut 2.0 — Design

Knut is a small, focused smart-home daemon: lights, rooms, groups, scenes and
scripted automations, exposed to Apple Home. No frontend. Everything is
configured in a Ruby DSL.

## Stack

| Concern | Choice | Notes |
|---|---|---|
| Language | Rust, single binary | |
| DSL | mruby, statically linked via `minutus` | Fallback: thin own bindings on mruby's C API if `minutus` doesn't build against current mruby |
| HomeKit | `hap` crate (HAP over IP) as a bridge | Pre-1.0 and quiet; be prepared to fork/patch |
| Zigbee | zigbee2mqtt over MQTT | Coordinator is a TI CC2652 (Z-Stack). Native backend possible later behind the same adapter boundary |
| Hue | Hue bridge local API (CLIP v2, event stream) | |
| Tradfri gateway | not supported | Tradfri bulbs run via Zigbee |

zigbee2mqtt and Mosquitto run as separate services on the server.

The HomeKit layer talks only to groups, scenes and auto mode, never to device
adapters, so a Matter front end could later run alongside it.

## Domain model

- **Light** — one physical bulb, referenced by an adapter id (`hue:` or `zigbee:`).
- **Room** — named container of lights and groups, with a daylight profile.
- **Group** — several lights controlled as one entity. Exposed to HomeKit as one
  Lightbulb (on, brightness, color temperature). Individual lights stay hidden
  unless explicitly exposed.
- **Scene** — named set of light states, `auto: true|false`. Exposed to HomeKit as
  a momentary switch (turns itself off after ~1 s; tappable and Siri-able).
- **Trigger** — `on "<source>", <event>, ... do ... end`. Sources: `"Sun"`, `"Clock"`,
  later device events (e.g. motion).

## From demand to light

In auto, two values drive a group, each from its own curve: the **need** says how
much artificial light is wanted and decides how many stages are on; the
**brightness** is what each light that is on gets. Each tick, per group:

```
need ──────► staging ─────┐
(demand −    (which        ├──► brightness mapping ──► device
 daylight)    lights)      │    (per-light curve,
brightness ───────────────┘     e.g. dim accent)
```

1. **Need**
   - In the DSL, need and room daylight are 0–1.
   - In auto: `need = demand(now) − room daylight`, at least 0.
   - The need only picks the stages; it does not dim the lights. When daylight
     covers the demand, a group that is on keeps its first stage.
2. **Brightness** comes from its own curve (`brightness:` in `adapt`, 0–100), e.g.
   full during the day and dimming from about 3 h before bed. It never goes below a
   comfort minimum of 5 while the group is on; without `brightness:` it is 100.
3. **Staging** decides which lights are on (see below).
4. **Brightness mapping** is applied per light to the brightness it receives after
   staging. A spot mapped to be dimmer stays dimmer whenever staging turns it on.
   Result clamped to 1–100; a mapping never switches a light on or off.

A single exposed light counts as a group of one stage: it takes the brightness, and
need and daylight have no effect on it.

### What HomeKit shows, and manual override

- HomeKit shows a group's **value** (0–100): the mean brightness over all its
  lights, i.e. brightness × (lights on ÷ lights in the group).
- **Manual override** (dimming in HomeKit, a scene's `brightness:`, `knut set`) is
  hard: the value set replaces need and brightness. Room daylight is not
  subtracted. A colour temperature not set with it keeps following the auto curve
  until it is overridden too.
- The value covers the whole range of the group. Its stages are chosen as with a
  need, but with lower thresholds (60 / 45 instead of 95 / 75): low values light
  only the first stage, dimmed; while dimming up, the next stages join one after
  the other with cross-fades; from 60 every stage is on, and above that only the
  brightness rises, up to 100. With `n` lights and `k` of them on, each gets
  `value · n / k` — the inverse of what HomeKit shows, so moving the slider starts
  where it is.

### Staging

```ruby
group "Spots", lights: [:spot1, :spot2, :spot3] do
  stages [:spot2], [:spot1, :spot3]   # middle one first, then both outer ones
end
```

- Every light of the group is in exactly one stage.
- Knut turns on the fewest leading stages whose lights could carry the need at
  full brightness, measured as `need × 100 · n / k` for `k` of `n` lights. At least
  the first stage is on while the group is on.
- Hysteresis: add the next stage when the active lights would exceed 95 %,
  drop it again only once the smaller set would stay below 75 %, so lights don't
  flicker at the threshold. A value set by the user uses 60 % and 45 % (see above).
  The state is kept in memory, not persisted; after a restart staging starts
  without it.
- A newly added stage fades in. In auto the lights already on keep their
  brightness; under a manual value they dim while it fades in, so total output
  stays constant. Stage changes take at least 1 s, also for HomeKit changes
  without a transition. A command that only changes colour temperature keeps the
  stages.
- Custom logic when `stages` isn't enough (`need` is 0–1, a manual value counts
  as value ÷ 100; no hysteresis):

  ```ruby
  staging { |need, now| now.hour < 9 ? [:spot1, :spot2, :spot3] : [:spot2] }
  ```

  A block that fails, or returns no lights or lights outside the group, is logged
  and all lights are used.
- A group has either `stages` or `staging`, not both.
- Groups without `stages` / `staging`: all lights on, each gets `need`.
- `knut set` stages too, without hysteresis.

### Brightness mapping

Per light within a group, applied after staging (see above). `x` is the brightness
the light receives (0–100):

```ruby
map :spot3, brightness: ->(x) { x * 0.8 }
```

## Schedule and curves

### Schedule per weekday

```ruby
schedule do
  weekdays wake: "06:30", bed: "23:00"
  friday   bed: "00:30"
  saturday wake: "08:30", bed: "00:30"
  sunday   wake: "08:30", bed: "23:00"
end
```

`:wake` and `:bed` in curves resolve to the current day's times. A bedtime before
the wake time is after midnight and belongs to the previous evening, so a Friday
night runs into Saturday without a jump. The previous day's times apply until the
middle of the night (halfway between its bedtime and today's wake time). Every
weekday needs both times; `knut check` prints them.

### Keyframe curves

`curve(*keyframes)` builds a periodic 24 h curve from `[time, value]` pairs. Times
are `"HH:MM"` or offsets from `:wake` / `:bed`. Neighbouring keyframes are joined
with cosine easing (no kinks); two equal values form a plateau. `curve.at(now)`
evaluates it. Offsets are whole minutes: `30.m`, `3.h`.

Curves with `:wake` / `:bed` need the `schedule` before them. On every weekday the
resolved keyframe times must go round the clock once, in the order given;
keyframes that cross over on some day (e.g. `:bed - 3.h` before `"17:00"` on an
early night) are a config error naming that day.

```ruby
demand = curve(
  [:bed + 1.h,   0.0],
  [:wake,        0.0],
  [:wake + 30.m, 1.0],
  ["17:00",      1.0],
  [:bed - 3.h,   0.6],
  [:bed - 1.h,   0.25])

brightness = curve(
  [:wake,        100],
  [:bed - 3.h,   100],
  [:bed - 1.h,    35],
  [:bed + 1.h,    35])

warmth = curve(
  [:bed + 1.h,   2200],
  [:wake,        2200],
  [:wake + 45.m, 4000],   # quickly cool to start the day
  ["15:00",      3000],   # gradually warmer
  [:bed - 3.h,   2800],   # evening plateau
  [:bed - 1.h,   2200])   # very warm for the late evening
```

Demand, brightness and warmth are driven by the clock (anchored on wake/bed);
daylight is driven by the sun and the weather.

### Background (research)

- Brown et al. 2022 (PLOS Biology): daytime ≥ 250 melanopic EDI lux at eye level,
  evening (from ~3 h before bed) ≤ 10, night ≤ 1.
- Intensity matters more than color temperature for melatonin (Souman et al. 2018);
  warm *and* dim in the evening is the effective lever.
- The Kruithof curve has no empirical support (Fotios 2017); the only robust comfort
  finding is to avoid very low light levels. Warmth, need and brightness are
  therefore independent curves.

## Room daylight

```ruby
room "Kitchen" do
  daylight 0.8, facing: :east
end

room "Living Room" do
  daylight 0.4, facing: [:south, :west]
end
```

- `daylight` (0–1): how much daylight the room gets overall (window area, shading).
- `facing`: window orientation(s), one of the 8 compass points (`:north`,
  `:northeast`, … `:northwest`).
- Room daylight = clear-sky estimate × weather factor. The clear-sky estimate is
  `min(1, daylight × (sky part + direct part))`:
  - **Sky part:** independent of orientation; eases in (cosine) with sun elevation
    from −6° to 30°.
  - **Direct part:** per window, only while the sun is above the horizon and in front
    of it: `cos(elevation) · max(0, cos(azimuth − facing))`, averaged over the
    windows (`daylight` already covers the total window area). Strongest with a low
    sun straight in front of the window. It fades in over the first 5° of elevation
    instead of jumping in at sunrise.
- Rooms without `daylight` get none subtracted.

### Weather factor

The clear-sky estimate overrates the light on winter and rainy days, so almost all
of the demand would be subtracted. `weather :open_meteo` scales it:

- Weather factor = global radiation ÷ the radiation a clear sky would give at that
  sun elevation, clamped to 0–1.
- Global radiation comes from Open-Meteo's `current` `shortwave_radiation` (DWD
  ICON, mean of the last 15 minutes) for the `location`; no API key. It is a model
  value, not a measurement: coarse for single clouds, good enough to tell a dull day
  from a sunny one.
- Clear-sky radiation is computed locally from the sun's elevation (Haurwitz model).
  Below 5° elevation both are too small for a useful ratio, and the factor stays
  where it is.
- Fetched every 15 minutes and eased towards once a minute (time constant
  10 minutes), so passing clouds don't make the lights pump. The first answer
  counts at once.
- If Open-Meteo cannot be reached, the last factor is kept for an hour, then 0.5;
  each failure logs a warning. Until the first answer the factor is 0.5.
- Without `weather` the factor is 1 (clear sky).
- This is the one cloud service Knut talks to; it gets only the location, and only
  when the config asks for it.
- A light sensor (Hue outdoor, IKEA VALLHORN) could later send the same factor to
  the engine instead.

## Auto mode

- Every HomeKit-controlled entity (group, or individually exposed light) is either
  **in auto** or **overridden**.
- **Hard override**: the user changes brightness or color temperature (via HomeKit,
  or via a scene with `auto: false`). Only that entity leaves auto. Switching on
  alone is not an override — it comes on at the current auto values.
- **Back into auto**: switching the entity off and on again, or turning the Auto
  switch on.
- **Auto switch** (one HomeKit Switch):
  - shows **on** only if every entity is in auto, otherwise **off**,
  - turning it **on** puts every entity back into auto,
  - turning it **off** takes every entity out of auto (lights stay where they are).
- **Scenes with `auto: true`** set a starting point; from the next sun event the sun
  handler takes over and blends from there with a transition.
- Overridden groups still use staging and brightness mapping; the value the user
  set replaces need and brightness (see "What HomeKit shows, and manual override").
- `adapt` only adjusts groups that are on and in auto; it never switches a group on.
  For an entity that is off, it remembers the values, and the entity comes on with
  them.
- A light in auto that is switched on outside Knut (wall switch, Hue app) gets the
  current auto values as soon as it reports on: its own, or else its group's,
  through the brightness mapping. Device reports still never change auto mode.
- A light that loses power at a wall switch becomes **unavailable**: zigbee2mqtt
  reports it offline, or it announces itself when power returns. Knut sends it
  nothing and HomeKit shows "No Response" until it reports again; a group does
  so only when every member is unavailable. A light that reports on after being
  unavailable counts as switched on outside Knut and gets the auto values.
- Actions from triggers never change auto mode. Only HomeKit, scenes and the Auto
  switch do.
- `turn_on` in an `auto: false` scene acts like switching on in HomeKit: if the
  entity was off, it goes back into auto.
- Apple's own Adaptive Lighting must stay disabled on Knut's lights.
- Native Home app scenes arrive as ordinary characteristic writes and therefore
  count as hard overrides.

## Sun

- Computed locally from `location lat:, lon:`.
- `on "Sun", :sun do |sun, now|` fires once per minute.
- `sun.elevation`, `sun.azimuth` (degrees, azimuth clockwise from north),
  `sun.sunrise`, `sun.sunset` (today's times as `Time`).

```ruby
on "Sun", :sun do |sun, now|
  adapt all_groups, need: demand.at(now), brightness: brightness.at(now),
        kelvin: warmth.at(now), transition: 60
end
```

`adapt` subtracts each group's room daylight from `need` itself. It takes groups
and individually exposed lights (a light counts as a group of one stage in its
room), and at least one of `need:`, `brightness:` and `kelvin:`. Without `need:`
every stage is on; without `brightness:` the lights that are on get 100. It sends
something only when the values change, so lights don't flicker every minute.

## Other DSL

Locations, adapters, scenes, triggers, actions and queries are described in
the DSL reference, [docs/dsl.md](docs/dsl.md).

## HomeKit

- Rooms cannot be set by a bridge; they are assigned once in the Home app.
- Every exposed entity (group, scene, Auto switch) gets a **stable accessory ID**
  derived from its config name and persisted under `/var/lib/knut`, so reordering
  or extending the config never scrambles room assignments.
- The configuration number (`c#`) is bumped whenever the exposed accessories change.
- Pairings (iPhone and home hub) are persisted under `/var/lib/knut`.

## CLI

- `knut check <config.rb>` — parse and validate, print the model or errors with line numbers.
- `knut discover` — list adapter devices not referenced in the config and print
  ready-to-paste DSL snippets.
- `knut set <Room/Entity> <value>` — control from the command line.
- `knut run` — the daemon.

## Persistence

HomeKit pairing keys, accessory IDs and per-entity auto/override state live under
`/var/lib/knut`.

## Build order

Each step runs on its own.

1. Skeleton: Cargo crate, mruby loads the DSL, model types, `knut check`.
2. zigbee2mqtt adapter + `knut discover`.
3. Hue adapter.
4. Groups, brightness mapping, `knut set`.
5. HomeKit bridge exposing groups.
6. Sun computation (elevation, azimuth, sunrise, sunset) + `on "Sun", :sun`.
7. Scenes as momentary switches, auto mode and the Auto switch.
8. Clock triggers and device-event automations.
9. NixOS module (mDNS must cross VLANs for HomeKit).
10. Schedule per weekday, keyframe curves, room daylight, need-based `adapt`.
11. Staging (`stages`, custom `staging` block, hysteresis, cross-fade).
12. Need picks stages, brightness curve lights them; weather factor from Open-Meteo.

## Code style

See [CONTRIBUTE.md](CONTRIBUTE.md), "Conventions".

License: GPL-3.0 (kept from v1). Mascot: Knut the penguin.
