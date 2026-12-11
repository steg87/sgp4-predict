mod common;

use chrono::{DateTime, Duration, Utc};
use sgp4_predict::{
    DateTimeIter, Degrees, FallibleIter, GeodeticPoint, IlluminationState, IntervalRange,
    Observation, Predictor, ShadowModel, Transit,
};
use std::collections::BTreeMap;

/// Propagate the satellite state in TEME and ECEF frames for the next day, sampled every 15 minutes.
#[test]
fn daily_state_vectors() {
    let tle = common::create_tle();
    let p = Predictor::new(&tle).unwrap();

    let start = p.epoch();
    let end = start + Duration::days(1);

    println!("time,x [km],y [km],z [km],vx [km/s],vy [km/s],vz [km/s]");
    for (t, teme) in p
        .prediction_iter(start..end, Duration::minutes(15))
        .skip_errors()
    {
        println!(
            "{},{:.3},{:.3},{:.3},{:.3},{:.3},{:.3}",
            t.format("%Y-%m-%d %H:%M:%S"),
            teme.position.x / 1000.0,
            teme.position.y / 1000.0,
            teme.position.z / 1000.0,
            teme.velocity.x / 1000.0,
            teme.velocity.y / 1000.0,
            teme.velocity.z / 1000.0,
        );
    }
}

/// Check if a transit is in progress at a given time, and determine that start and end bounds if
/// so.
#[test]
fn current_ground_station_pass() {
    let tle = common::create_tle();
    let p = Predictor::new(&tle).unwrap();
    let gs = GeodeticPoint {
        latitude: Degrees(55.8642),
        longitude: Degrees(-4.2518),
        altitude: 40.0,
    };

    let start = p.epoch();
    let end = start + Duration::days(1);

    // Find the next transit so we have a known "mid-pass" time to hand to detect_transit.
    let transit: Transit = p
        .transits_iter(gs, start..end, Degrees(5.0))
        .next()
        .expect("no transits during search interval")
        .expect("error calculating transit");

    // Simulate receiving the satellite 1/3 into the pass.
    let now = transit.start + (transit.end - transit.start) / 3;

    // Recover the full pass window from a single timestamp.
    let detected = p
        .detect_transit(now, gs, Degrees(5.0))
        .expect("propagation error")
        .expect("satellite is not overhead at the given time");

    println!(
        "Pass window: {} → {} ({} s)",
        detected.start.format("%Y-%m-%d %H:%M:%S"),
        detected.end.format("%Y-%m-%d %H:%M:%S"),
        (detected.end - detected.start).num_seconds(),
    );

    // Sample observations across the detected pass so we can see the full arc.
    println!("time,azimuth [deg],elevation [deg],range [km],range rate [km/s]");
    for (t, obs) in p
        .observation_iter(gs, detected, Duration::seconds(10))
        .include_end()
        .skip_errors()
    {
        println!(
            "{},{:.2},{:.2},{:.3},{:.3}",
            t.format("%Y-%m-%d %H:%M:%S"),
            obs.azimuth.to_degrees(),
            obs.elevation.to_degrees(),
            obs.range / 1000.0,
            obs.range_rate / 1000.0,
        );
    }
}

/// Find the next ground station pass above 15° and sample the observations for it, including the
/// end time.
#[test]
fn next_ground_station_pass() {
    let tle = common::create_tle();
    let p = Predictor::new(&tle).unwrap();
    let gs = GeodeticPoint {
        latitude: Degrees(55.8642),
        longitude: Degrees(-4.2518),
        altitude: 40.0,
    };

    let start = p.epoch();
    let end = start + Duration::days(1);

    // The iterator is lazy, so this scans only as far as the first transit.
    let next_transit = p
        .transits_iter(gs, start..end, Degrees(15.0))
        .next()
        .expect("no transits during search interval")
        .expect("error calculating transit");

    println!("time,azimuth [deg], elevation [deg], range [km], range rate [km/s]");
    for (t, observation) in p
        // Transit implements IntervalRange, so it doubles as the interval here.
        .observation_iter(gs, next_transit, Duration::seconds(10))
        // Sample the transit end time as well as the regular steps.
        .include_end()
        .skip_errors()
    {
        println!(
            "{},{:.2},{:.2},{:.3},{:.3}",
            t.format("%Y-%m-%d %H:%M:%S"),
            observation.azimuth.to_degrees(),
            observation.elevation.to_degrees(),
            observation.range / 1000.0,
            observation.range_rate / 1000.0
        )
    }
}

/// Point the spacecraft at a ground station across a pass: the direction to it in the satellite's
/// own LVLH frame, plus the slant range and range rate an RF link budget needs.
#[test]
fn pointing_at_a_ground_station() {
    let tle = common::create_tle();
    let p = Predictor::new(&tle).unwrap();
    let gs = GeodeticPoint {
        latitude: Degrees(55.8642),
        longitude: Degrees(-4.2518),
        altitude: 40.0,
    };

    let start = p.epoch();
    let next_transit = p
        .transits_iter(gs, start..start + Duration::days(1), Degrees(15.0))
        .next()
        .expect("no transits during search interval")
        .expect("error calculating transit");

    println!("time,off nadir [deg],x,y,z,range [km],range rate [km/s]");
    // A Transit is an interval, so DateTimeIter walks the pass directly.
    for t in DateTimeIter::new(next_transit, Duration::seconds(30)) {
        let pointing = p.point_at(t, gs).expect("error pointing at ground station");

        // The direction is a unit vector in LVLH: +Z is nadir, +X along-track,
        // +Y the negative orbit normal. Compose it with the antenna's mounting
        // rotation to index a gain pattern; `off_nadir` is the special case for
        // a nadir-mounted boresight.
        let d = pointing.direction;
        println!(
            "{},{:.3},{:.4},{:.4},{:.4},{:.3},{:.3}",
            t.format("%Y-%m-%d %H:%M:%S"),
            pointing.off_nadir().degrees(),
            d.x,
            d.y,
            d.z,
            pointing.range / 1000.0,
            pointing.range_rate / 1000.0,
        );
    }
}

/// Calculate ground station passes over 10° for the next 3 days
#[test]
fn ground_station_passes() {
    let tle = common::create_tle();
    let p = Predictor::new(&tle).unwrap();
    let gs = GeodeticPoint {
        latitude: Degrees(55.8642),
        longitude: Degrees(-4.2518),
        altitude: 40.0,
    };

    let start = p.epoch();
    let end = start + Duration::days(3);

    struct GroundStationPass {
        start: DateTime<Utc>,
        end: DateTime<Utc>,
        aos: Observation, // Acquisition of signal
        los: Observation, // Loss of signal
        tca: Observation, // Time of closest approach
    }

    println!("start,end,aos_azimuth_deg,los_azimuth_deg,tca_elevation_deg,duration");
    for pass in p
        .transits_iter(gs, start..end, Degrees(10.0))
        .skip_errors()
        .map(|t| GroundStationPass {
            start: t.start(),
            end: t.end(),
            aos: p
                .observe_at(t.start(), gs)
                .expect("failed to calculate aos"),
            los: p.observe_at(t.end(), gs).expect("failed to calculate los"),
            tca: p.max_elevation(t, gs).expect("failed to calculate tca").1,
        })
    {
        println!(
            "{},{},{:.2},{:.2},{:.2},{}",
            pass.start.format("%Y-%m-%d %H:%M:%S"),
            pass.end.format("%Y-%m-%d %H:%M:%S"),
            pass.aos.azimuth.to_degrees(),
            pass.los.azimuth.to_degrees(),
            pass.tca.elevation.to_degrees(),
            humantime::format_duration(std::time::Duration::from_secs(
                (pass.end - pass.start).num_seconds() as u64
            ))
        )
    }
}

/// Calculate ground station passes over the next 3 days for a station whose horizon is blocked by
/// hills to the east. A pass that dips behind the hills is reported as two transits.
#[test]
fn masked_ground_station_passes() {
    use sgp4_predict::HorizonMask;

    let tle = common::create_tle();
    let p = Predictor::new(&tle).unwrap();
    let gs = GeodeticPoint {
        latitude: Degrees(55.8642),
        longitude: Degrees(-4.2518),
        altitude: 40.0,
    };

    // (azimuth, elevation) in degrees, linear between points and wrapping past north. Raised to
    // a 5° floor so the open sky elsewhere still needs 5° of elevation.
    let mask = HorizonMask::new([
        (Degrees(0.0), Degrees(0.0)),
        (Degrees(60.0), Degrees(0.0)),
        (Degrees(90.0), Degrees(20.0)),
        (Degrees(120.0), Degrees(0.0)),
    ])
    .unwrap()
    .with_floor(Degrees(5.0));

    let start = p.epoch();
    let end = start + Duration::days(3);

    println!("start,end,aos_azimuth_deg,los_azimuth_deg,duration");
    for t in p.transits_iter(gs, start..end, &mask).skip_errors() {
        let aos = p
            .observe_at(t.start(), gs)
            .expect("failed to calculate aos");
        let los = p.observe_at(t.end(), gs).expect("failed to calculate los");
        println!(
            "{},{},{:.2},{:.2},{}",
            t.start().format("%Y-%m-%d %H:%M:%S"),
            t.end().format("%Y-%m-%d %H:%M:%S"),
            aos.azimuth.to_degrees(),
            los.azimuth.to_degrees(),
            humantime::format_duration(std::time::Duration::from_secs(
                t.duration().num_seconds() as u64
            )),
        );
    }
}

/// Calculate all sunlit windows for the satellite over the next 3 days.
#[test]
fn sunlight_windows() {
    let tle = common::create_tle();
    let p = Predictor::new(&tle).unwrap();

    let start = p.epoch();
    let end = start + Duration::days(3);

    println!("start,end,duration");
    for window in p
        .illumination_iter(start..end)
        .skip_errors()
        .filter(|w| w.state == IlluminationState::Sunlit)
    {
        println!(
            "{},{},{}",
            window.start.format("%Y-%m-%d %H:%M:%S"),
            window.end.format("%Y-%m-%d %H:%M:%S"),
            humantime::format_duration(std::time::Duration::from_secs(
                window.duration().num_seconds() as u64
            )),
        );
    }
}

/// Total the time spent sunlit, in penumbra and in eclipse over the next 3 days, under the conical
/// shadow model, e.g. for a power budget.
#[test]
fn illumination_budget() {
    let tle = common::create_tle();
    let p = Predictor::new(&tle)
        .unwrap()
        .with_shadow_model(ShadowModel::Conical);

    let start = p.epoch();
    let end = start + Duration::days(3);

    let mut totals: BTreeMap<IlluminationState, Duration> = BTreeMap::new();
    for window in p.illumination_iter(start..end).skip_errors() {
        *totals.entry(window.state).or_default() += window.duration();
    }

    println!("state,duration");
    for (state, total) in totals {
        println!(
            "{state:?},{}",
            humantime::format_duration(std::time::Duration::from_secs(total.num_seconds() as u64)),
        );
    }
}

/// Find all transits above 30° over the next 3 days and clamp them to the eclipse sections only.
#[test]
fn eclipse_transits() {
    let tle = common::create_tle();
    let p = Predictor::new(&tle).unwrap();
    let gs = GeodeticPoint {
        latitude: Degrees(55.8642),
        longitude: Degrees(-4.2518),
        altitude: 40.0,
    };

    let start = p.epoch();
    let end = start + Duration::days(3);

    // For each transit, compute illumination windows scoped to that pass and
    // retain only the eclipse portions.
    let mut n_transits = 0;
    let mut n_windows = 0;
    println!("start,end,duration");
    for transit in p.transits_iter(gs, start..end, Degrees(30.0)).skip_errors() {
        n_transits += 1;
        for window in p
            .illumination_iter(transit)
            .skip_errors()
            .filter(|w| matches!(w.state, IlluminationState::Eclipse))
        {
            n_windows += 1;
            println!(
                "{},{},{}",
                window.start.format("%Y-%m-%d %H:%M:%S"),
                window.end.format("%Y-%m-%d %H:%M:%S"),
                humantime::format_duration(std::time::Duration::from_secs(
                    window.duration().num_seconds() as u64
                )),
            );
        }
    }
    println!("{} transits filtered out", n_transits - n_windows);
}

/// Handle both iterator error classes in one scan: skip the individual passes that fail to refine,
/// but stop and report if propagation itself starts failing.
#[test]
fn resilient_pass_scan() {
    let tle = common::create_tle();
    let p = Predictor::new(&tle).unwrap();
    let gs = GeodeticPoint {
        latitude: Degrees(55.8642),
        longitude: Degrees(-4.2518),
        altitude: 40.0,
    };

    let start = p.epoch();
    let end = start + Duration::days(3);

    // A pass that fails to refine is a local failure — the scan has already moved past it, so the
    // next pass is unaffected. Drop it and keep a count. `skip_errors()` discards silently and
    // `log_errors()` logs at warn; `on_error` is the one that can also count.
    let mut unrefined = 0usize;
    let passes = p
        .transits_iter(gs, start..end, Degrees(10.0))
        .on_error(|e| {
            unrefined += 1;
            tracing::warn!(error = %e, "skipping unrefined pass");
        });

    println!("start,end,samples");
    for transit in passes {
        // A propagation failure is deterministic in the elements, so it repeats at every sample: a
        // run of them means the TLE is unusable, not that one sample was awkward. Stop after three
        // in a row. `until_error()` is the zero-tolerance case.
        let mut samples = p
            .observation_iter(gs, transit, Duration::seconds(10))
            .tolerate_errors(3);

        // Iterate `&mut` so the adapter survives the loop and can be asked why it stopped.
        let n = samples.by_ref().count();

        if let Some(e) = samples.error() {
            println!("propagation gave up mid-pass: {e}");
            break;
        }

        println!(
            "{},{},{n}",
            transit.start.format("%Y-%m-%d %H:%M:%S"),
            transit.end.format("%Y-%m-%d %H:%M:%S"),
        );
    }

    println!("{unrefined} passes dropped");
}

/// Find the overpasses of a region on the ground over the next week, and report the sub-satellite
/// point at each boundary crossing.
#[test]
fn area_of_interest_overpasses() {
    use sgp4_predict::Rectangle;

    let tle = common::create_tle();
    let p = Predictor::new(&tle).unwrap();

    // A latitude/longitude box: its north and south edges follow their parallels exactly. A
    // `Polygon` of the same four corners would bow poleward; `Circle` covers circular areas.
    let area = Rectangle::new(
        (Degrees(50.0), Degrees(-10.0)),
        (Degrees(60.0), Degrees(2.0)),
    )
    .unwrap();

    let start = p.epoch();
    let end = start + Duration::days(7);

    println!("entry,exit,entry_lat,entry_lon,exit_lat,exit_lon,duration");
    for window in p.aoi_iter(&area, start..end).skip_errors() {
        let entry = p.sub_point(window.start).expect("propagation error");
        let exit = p.sub_point(window.end).expect("propagation error");
        println!(
            "{},{},{:.4},{:.4},{:.4},{:.4},{}",
            window.start.format("%Y-%m-%d %H:%M:%S"),
            window.end.format("%Y-%m-%d %H:%M:%S"),
            entry.latitude,
            entry.longitude,
            exit.latitude,
            exit.longitude,
            humantime::format_duration(std::time::Duration::from_secs(
                window.duration().num_seconds() as u64
            )),
        );
    }
}

/// Calculate all apogee and perigee events for the next 3 days.
#[test]
fn apsides() {
    use sgp4_predict::ApsisEvent;

    let tle = common::create_tle();
    let p = Predictor::new(&tle).unwrap();

    let start = p.epoch();
    let end = start + Duration::days(3);

    println!("time,event,altitude [km]");
    for apsis in p.apsis_iter(start..end).skip_errors() {
        println!(
            "{},{},{:.3}",
            apsis.time.format("%Y-%m-%d %H:%M:%S"),
            match apsis.event {
                ApsisEvent::Apogee => "apogee",
                ApsisEvent::Perigee => "perigee",
            },
            apsis.altitude / 1000.0,
        );
    }
}

/// Compare the published mean elements with the osculating elements at the epoch and a day later.
/// The two differ by J2 periodics, about 10 km in semi-major axis, so they are not interchangeable.
#[test]
fn orbit_summary() {
    let tle = common::create_tle();
    let p = Predictor::new(&tle).unwrap();

    let mean = p.mean_elements();
    println!(
        "mean @ {}: inclination {:.4}, eccentricity {:.6}, period {}, bstar {:e}",
        mean.epoch.format("%Y-%m-%d %H:%M:%S"),
        mean.inclination.to_degrees(),
        mean.eccentricity,
        humantime::format_duration(std::time::Duration::from_secs(
            mean.period.num_seconds() as u64
        )),
        mean.bstar,
    );

    println!("time,semi_major_axis_km,eccentricity,perigee_alt_km,apogee_alt_km");
    for t in [p.epoch(), p.epoch() + Duration::days(1)] {
        let osc = p.osculating_elements(t).expect("propagation error");
        println!(
            "{},{:.3},{:.6},{:.3},{:.3}",
            t.format("%Y-%m-%d %H:%M:%S"),
            osc.semi_major_axis / 1000.0,
            osc.eccentricity,
            osc.perigee_altitude / 1000.0,
            osc.apogee_altitude / 1000.0,
        );
    }
}

/// List the ascending-node crossings over the next day, with the longitude at which each one
/// crosses the equator. Argument of latitude 0° is the ascending node; 180° would give the
/// descending node.
#[test]
fn ascending_nodes() {
    let tle = common::create_tle();
    let p = Predictor::new(&tle).unwrap();

    let start = p.epoch();
    let end = start + Duration::days(1);

    println!("time,longitude_deg");
    for t in p.arg_lat_iter(start..end, Degrees(0.0)).skip_errors() {
        let point = p.sub_point(t).expect("propagation error");
        println!("{},{:.4}", t.format("%Y-%m-%d %H:%M:%S"), point.longitude);
    }
}
