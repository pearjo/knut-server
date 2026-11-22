//! The weather factor: how much of the clear-sky daylight actually comes
//! through the clouds, 0–1. Room daylight is the clear-sky estimate times
//! this factor (DESIGN.md, "Room daylight").
//!
//! The factor is the global radiation Open-Meteo reports for the location
//! (DWD's ICON model, mean of the last 15 minutes) divided by the radiation
//! a clear sky would give at that sun elevation. It is fetched every 15
//! minutes and eased towards once a minute, so passing clouds don't make
//! the lights pump. A light sensor could later send the same factor.
//!
//! This module does not decide what the factor does to the lights; the
//! engine reads it when it subtracts daylight.

use std::time::Duration;

use anyhow::{Context, Result};
use chrono::{DateTime, NaiveDateTime, Utc};
use serde::Deserialize;
use tokio::sync::watch;
use tokio::time::Instant;

use crate::model::Location;
use crate::sun;

const OPEN_METEO_URL: &str = "https://api.open-meteo.com/v1/dwd-icon";
/// Open-Meteo's model data changes every 15 minutes.
const FETCH_EVERY: Duration = Duration::from_secs(15 * 60);
const STEP_EVERY: Duration = Duration::from_secs(60);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(20);
/// Time constant of the easing, in steps: after 10 minutes the factor has
/// gone about two thirds of the way to a new value.
const EASING_STEPS: f64 = 10.0;
/// Below this sun elevation, in degrees, both radiations are so small that
/// their ratio says little; the factor then stays where it is.
const MIN_ELEVATION: f64 = 5.0;
/// Used when there has been no answer for [`STALE_AFTER`]: half of the
/// clear-sky daylight is subtracted, a middle ground between sun and rain.
const FALLBACK_FACTOR: f64 = 0.5;
const STALE_AFTER: Duration = Duration::from_secs(60 * 60);

/// Starts asking Open-Meteo for the weather at `location` and returns the
/// eased weather factor, which changes once a minute.
pub(crate) fn start(location: &Location) -> watch::Receiver<f64> {
    let (sender, receiver) = watch::channel(FALLBACK_FACTOR);
    let location = location.clone();
    tokio::spawn(async move { follow_open_meteo(location, sender).await });
    receiver
}

/// Fetches every [`FETCH_EVERY`] and eases the factor every
/// [`STEP_EVERY`], until the engine stops listening.
async fn follow_open_meteo(location: Location, sender: watch::Sender<f64>) {
    let client = reqwest::Client::new();
    let mut weather = Weather::new();
    let mut next_fetch = Instant::now();
    loop {
        if Instant::now() >= next_fetch {
            let measured = fetch(&client, &location).await;
            weather.take(measured, &location, Instant::now());
            next_fetch += FETCH_EVERY;
        }
        if sender.send(weather.step()).is_err() {
            return;
        }
        tokio::time::sleep(STEP_EVERY).await;
    }
}

/// Global radiation as Open-Meteo reports it.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Measurement {
    /// W/m², mean over the interval before `time`.
    radiation: f64,
    /// The middle of the interval the mean covers.
    time: DateTime<Utc>,
}

/// What the `current` part of an Open-Meteo answer holds.
#[derive(Debug, Deserialize)]
struct Answer {
    current: Current,
}

#[derive(Debug, Deserialize)]
struct Current {
    /// The end of the interval, in GMT, like `"2026-11-22T08:30"`.
    time: String,
    /// Seconds the mean covers.
    interval: i64,
    shortwave_radiation: f64,
}

async fn fetch(client: &reqwest::Client, location: &Location) -> Result<Measurement> {
    let query = [
        ("latitude", location.lat.to_string()),
        ("longitude", location.lon.to_string()),
        ("current", "shortwave_radiation".to_string()),
    ];
    let response = client
        .get(OPEN_METEO_URL)
        .query(&query)
        .timeout(REQUEST_TIMEOUT)
        .send()
        .await
        .context("cannot reach Open-Meteo")?;
    let response = response
        .error_for_status()
        .context("Open-Meteo refused the request")?;
    let answer: Answer = response
        .json()
        .await
        .context("cannot read Open-Meteo's answer")?;
    measurement(answer.current)
}

fn measurement(current: Current) -> Result<Measurement> {
    let end = NaiveDateTime::parse_from_str(&current.time, "%Y-%m-%dT%H:%M")
        .with_context(|| format!("Open-Meteo sent the time {:?}", current.time))?;
    let middle = end.and_utc() - chrono::Duration::seconds(current.interval / 2);
    Ok(Measurement {
        radiation: current.shortwave_radiation,
        time: middle,
    })
}

/// The weather factor as it eases towards the latest measurement.
#[derive(Debug)]
struct Weather {
    /// What the factor eases towards.
    target: f64,
    /// What the engine sees.
    eased: f64,
    /// When the last useful answer came; `None` before the first.
    last_answer: Option<Instant>,
}

impl Weather {
    fn new() -> Self {
        Self {
            target: FALLBACK_FACTOR,
            eased: FALLBACK_FACTOR,
            last_answer: None,
        }
    }

    /// Takes the result of a fetch at `now`. A failure keeps the last
    /// factor for up to an hour, then falls back to [`FALLBACK_FACTOR`].
    /// The first answer is taken at once instead of eased into.
    fn take(&mut self, measured: Result<Measurement>, location: &Location, now: Instant) {
        let measurement = match measured {
            Ok(measurement) => measurement,
            Err(error) => {
                self.missed(&error, now);
                return;
            }
        };

        let elevation = sun::position(location.lat, location.lon, measurement.time).elevation;
        let Some(factor) = weather_factor(measurement.radiation, elevation) else {
            return;
        };
        log::debug!(
            "weather factor {factor:.2}: {:.0} W/m² of {:.0} with a clear sky",
            measurement.radiation,
            clear_sky_radiation(elevation)
        );
        if self.last_answer.is_none() {
            self.eased = factor;
        }
        self.target = factor;
        self.last_answer = Some(now);
    }

    fn missed(&mut self, error: &anyhow::Error, now: Instant) {
        let stale = self
            .last_answer
            .is_none_or(|last| now.duration_since(last) >= STALE_AFTER);
        if stale {
            log::warn!("weather: {error:#}; using a factor of {FALLBACK_FACTOR}");
            self.target = FALLBACK_FACTOR;
        } else {
            log::warn!("weather: {error:#}; keeping a factor of {:.2}", self.target);
        }
    }

    /// Eases one step towards the target and returns the factor.
    fn step(&mut self) -> f64 {
        let share = 1.0 - (-1.0 / EASING_STEPS).exp();
        self.eased += (self.target - self.eased) * share;
        self.eased
    }
}

/// The share of clear-sky radiation that `radiation` (W/m²) is at sun
/// `elevation` (degrees), 0–1. `None` while the sun is too low to tell.
fn weather_factor(radiation: f64, elevation: f64) -> Option<f64> {
    if elevation < MIN_ELEVATION {
        return None;
    }
    let factor = radiation / clear_sky_radiation(elevation);
    Some(factor.clamp(0.0, 1.0))
}

/// Global radiation under a clear sky in W/m², after Haurwitz (1945): a
/// one-line model that needs only the sun's elevation and is close to
/// measurements in Central Europe.
fn clear_sky_radiation(elevation: f64) -> f64 {
    let sine = elevation.to_radians().sin().max(0.0);
    if sine == 0.0 {
        return 0.0;
    }
    1098.0 * sine * (-0.057 / sine).exp()
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn berlin() -> Location {
        Location {
            lat: 52.52,
            lon: 13.40,
        }
    }

    fn noon() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 11, 22, 11, 0, 0).unwrap()
    }

    /// A measurement around noon in late November that is `share` of a
    /// clear sky.
    fn at_noon(share: f64) -> Result<Measurement> {
        let location = berlin();
        let elevation = sun::position(location.lat, location.lon, noon()).elevation;
        Ok(Measurement {
            radiation: share * clear_sky_radiation(elevation),
            time: noon(),
        })
    }

    #[test]
    fn clear_sky_radiation_grows_with_the_sun() {
        assert_eq!(clear_sky_radiation(-3.0), 0.0);
        let low = clear_sky_radiation(10.0);
        let high = clear_sky_radiation(60.0);
        assert!((120.0..160.0).contains(&low), "{low}");
        assert!((850.0..950.0).contains(&high), "{high}");
    }

    #[test]
    fn the_factor_is_the_share_of_a_clear_sky() {
        let clear = clear_sky_radiation(30.0);
        assert_eq!(weather_factor(clear / 4.0, 30.0), Some(0.25));
        assert_eq!(weather_factor(clear * 1.3, 30.0), Some(1.0), "capped at 1");
        assert_eq!(weather_factor(10.0, 3.0), None, "sun too low");
    }

    #[test]
    fn reads_open_meteo_times_as_the_middle_of_the_interval() {
        let current = Current {
            time: "2026-11-22T08:30".into(),
            interval: 900,
            shortwave_radiation: 91.0,
        };
        let measurement = measurement(current).unwrap();
        assert_eq!(
            measurement.time,
            Utc.with_ymd_and_hms(2026, 11, 22, 8, 22, 30).unwrap()
        );
    }

    #[test]
    fn the_first_answer_counts_at_once_and_later_ones_ease_in() {
        let mut weather = Weather::new();
        let start = Instant::now();

        weather.take(at_noon(0.2), &berlin(), start);
        let first = weather.step();
        assert!((first - 0.2).abs() < 1e-9, "{first}");

        weather.take(at_noon(1.0), &berlin(), start + FETCH_EVERY);
        let after_one_step = weather.step();
        assert!(
            after_one_step < 0.35,
            "eases, does not jump: {after_one_step}"
        );
        for _ in 0..30 {
            weather.step();
        }
        assert!(weather.step() > 0.9, "arrives after half an hour");
    }

    #[test]
    fn without_answers_the_factor_falls_back_after_an_hour() {
        let mut weather = Weather::new();
        let start = Instant::now();
        let failure = || Err(anyhow::anyhow!("offline"));
        weather.take(at_noon(0.9), &berlin(), start);
        let kept = weather.target;

        weather.take(failure(), &berlin(), start + FETCH_EVERY);
        assert_eq!(weather.target, kept, "keeps the last factor at first");
        weather.take(failure(), &berlin(), start + STALE_AFTER);
        assert_eq!(weather.target, FALLBACK_FACTOR);
    }
}
