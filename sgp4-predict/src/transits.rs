//! Transit (satellite pass) detection and iteration.
//!
//! [`TransitIter`] uses an adaptive step-size strategy to scan efficiently:
//! large steps when the satellite is descending or far below `min_elevation`,
//! smaller steps as it approaches. Each Outside→Inside transition is refined
//! to millisecond accuracy with the bracketed hybrid solver.
//!
//! It is a thin wrapper over the generic [`WindowIter`](crate::WindowIter):
//! the event function is `elevation − min_elevation` and transits are the
//! windows where it is positive.
//!
//! A [`Transit`] also implements [`IntervalRange`], so it can be passed
//! directly to [`Predictor::prediction_iter`] or [`Predictor::observation_iter`]
//! to iterate over a specific pass.
//!
//! [`IntervalRange`]: crate::IntervalRange
//! [`Predictor::prediction_iter`]: crate::Predictor::prediction_iter
//! [`Predictor::observation_iter`]: crate::Predictor::observation_iter

use std::f64::consts::TAU;

use chrono::{DateTime, Duration, Utc};

use crate::{
    Error, Predictor, Result,
    angle::{Azimuth, Elevation, Radians},
    detect::{
        self, Direction, EventFunction, EventIter, FixedStep, MIN_POSITIVE_STEP, Sample,
        ThresholdStep, WindowIter,
    },
    frames::GeodeticPoint,
    observe::Observation,
    roots::Refinement,
    time,
    time::IntervalRange,
};

/// A satellite pass — the window during which the satellite is above
/// `min_elevation` as seen from the observer.
///
/// Implements [`IntervalRange`](crate::IntervalRange), so it can be passed
/// directly to prediction and observation iterators to cover a specific pass,
/// and [`TimeWindow`](crate::TimeWindow) for
/// [`clip_to`](crate::TimeWindow::clip_to).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Transit {
    /// Acquisition of Signal: when the satellite rises above `min_elevation`.
    pub start: DateTime<Utc>,
    /// Loss of Signal: when the satellite drops below `min_elevation`.
    pub end: DateTime<Utc>,
}

impl Transit {
    /// Build a transit from its AoS and LoS times.
    #[must_use]
    pub fn new(start: DateTime<Utc>, end: DateTime<Utc>) -> Self {
        Self { start, end }
    }
}

impl time::IntervalRange for Transit {
    fn start(&self) -> DateTime<Utc> {
        self.start
    }
    fn end(&self) -> DateTime<Utc> {
        self.end
    }
}

impl time::TimeWindow for Transit {
    fn with_bounds(&self, start: DateTime<Utc>, end: DateTime<Utc>) -> Self {
        Self::new(start, end)
    }
}

/// Event function: the satellite's elevation above `min_elevation`, with its
/// rate of change as the derivative (enabling Newton-Raphson refinement and
/// adaptive stepping).
#[derive(Debug, Clone)]
pub(crate) struct ElevationAboveMin {
    predictor: Predictor,
    observer: GeodeticPoint,
    min_elevation: f64,
    horizon_mask: Option<HorizonMask>,
}

impl EventFunction for ElevationAboveMin {
    fn sample(&mut self, t: DateTime<Utc>) -> Result<Option<Sample>> {
        let enu = self
            .predictor
            .propagate(t)?
            .to_ecef(t)
            .to_enu(self.observer);
        let (el, el_rate) = enu.elevation_and_rate();
        let mut value = el - self.min_elevation;
        // The mask is only consulted for a sample that is already visible. Where
        // it is higher than `min_elevation`, `el - mask` is the signed distance
        // to the effective threshold, so the value stays continuous across the
        // crossing. `rate` remains the elevation rate, which ignores the mask's
        // own slope in azimuth: refinement still converges (Brent is the
        // fallback) but the step can overshoot a sliver narrower than itself.
        if value > 0.0
            && let Some(mask) = &self.horizon_mask
        {
            value = value.min(el - mask.at(enu.azimuth()));
        }
        Ok(Some(Sample {
            time: t,
            value,
            rate: Some(el_rate),
        }))
    }
}

/// One linear piece of a [`HorizonMask`]: elevation `el` at azimuth `az`,
/// rising `slope` radians per radian of azimuth until the next piece.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Segment {
    az: f64,
    el: f64,
    slope: f64,
}

/// An azimuth-dependent minimum elevation, linearly interpolated between the
/// points it was built from and wrapping across north.
///
/// Azimuth is measured as in [`Observation::azimuth`]: from north, clockwise.
/// Build it once with [`HorizonMask::from_slice`] and pass it to
/// [`TransitIterOpts::horizon_mask`].
#[derive(Debug, Clone, PartialEq)]
pub struct HorizonMask {
    segments: Vec<Segment>,
}

impl HorizonMask {
    /// Build a mask from `(azimuth, elevation)` points, in any order.
    ///
    /// Returns [`Error::InvalidHorizonMask`] if `points` is empty, holds a
    /// non-finite value, or repeats an azimuth (modulo 360°).
    pub fn from_slice(points: &[(Azimuth, Elevation)]) -> Result<Self> {
        let bad = |msg: &str| Err(Error::InvalidHorizonMask(msg.into()));
        if points.is_empty() {
            return bad("no points");
        }
        if points
            .iter()
            .any(|(a, e)| !a.0.is_finite() || !e.0.is_finite())
        {
            return bad("non-finite value");
        }
        let mut pts: Vec<(f64, f64)> = points
            .iter()
            .map(|&(a, e)| (wrap(a.normalized().radians()), e.radians()))
            .collect();
        pts.sort_by(|a, b| a.0.total_cmp(&b.0));
        if pts.windows(2).any(|w| w[0].0 == w[1].0) {
            return bad("repeated azimuth");
        }
        let n = pts.len();
        let segments = (0..n)
            .map(|i| {
                let (az, el) = pts[i];
                // The last piece runs on to the first point, one turn later.
                let (next_az, next_el) = match pts.get(i + 1) {
                    Some(&p) => p,
                    None => (pts[0].0 + TAU, pts[0].1),
                };
                Segment {
                    az,
                    el,
                    slope: (next_el - el) / (next_az - az),
                }
            })
            .collect();
        Ok(Self { segments })
    }

    /// The mask elevation at `azimuth`.
    #[must_use]
    pub fn elevation_at(&self, azimuth: impl Into<Radians>) -> Radians {
        Radians(self.at(azimuth.into().to_f64()))
    }

    fn at(&self, azimuth: f64) -> f64 {
        let mut a = wrap(azimuth);
        let i = self.segments.partition_point(|s| s.az <= a);
        // Before the first point, the last piece is still running.
        let seg = match i.checked_sub(1) {
            Some(i) => self.segments[i],
            None => {
                a += TAU;
                self.segments[self.segments.len() - 1]
            }
        };
        seg.el + seg.slope * (a - seg.az)
    }
}

/// Normalise radians into `[0, 2π)`.
fn wrap(a: f64) -> f64 {
    let a = a.rem_euclid(TAU);
    if a >= TAU { 0.0 } else { a }
}

/// Tuning knobs for [`TransitIter`]'s coarse scan and window walk.
///
/// Pass a customised value to
/// [`Predictor::transits_iter_with_opts`](crate::Predictor::transits_iter_with_opts).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TransitIterOpts<'a> {
    /// Lower bound of the adaptive coarse-scan step (`ThresholdStep::min`).
    pub min_step: Duration,
    /// Upper bound of the adaptive coarse-scan step (`ThresholdStep::max`),
    /// raised to `min_step` if smaller.
    pub max_step: Duration,
    /// Fixed step used to walk from a transit's start to its end; an
    /// adaptive step could jump clear over the peak and out the far side.
    pub walk_step: Duration,
    /// A transit longer than this is reported as
    /// [`DetectError::WindowTooLong`](crate::DetectError::WindowTooLong).
    pub max_transit_duration: Duration,
    /// A transit already in progress at the interval start is discarded by
    /// default (only transits whose AOS falls within the interval are
    /// returned); set to `false` to instead walk backward past the interval
    /// start and find its true AOS.
    pub skip_leading_partial: bool,
    /// A transit still in progress at the interval end is walked forward
    /// past the interval to find its true LOS by default; set to `true` to
    /// instead clamp its end to the interval bounds.
    pub clamp_to_interval: bool,
    /// Terrain or obstruction profile: a pass only counts while the satellite
    /// is above both `min_elevation` and the mask at its azimuth. `None` (the
    /// default) applies `min_elevation` alone. Build the mask once and reuse it.
    pub horizon_mask: Option<&'a HorizonMask>,
}

impl Default for TransitIterOpts<'_> {
    fn default() -> Self {
        Self {
            min_step: Duration::seconds(10),
            max_step: Duration::minutes(10),
            walk_step: Duration::seconds(30),
            max_transit_duration: Duration::hours(1),
            skip_leading_partial: true,
            clamp_to_interval: false,
            horizon_mask: None,
        }
    }
}

/// Tuning knobs for [`Predictor::max_elevation`]'s scan.
///
/// Pass a customised value to
/// [`Predictor::max_elevation_with_opts`](crate::Predictor::max_elevation_with_opts).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct MaxElevationOpts {
    /// Fixed step used to scan for elevation-rate zero crossings.
    pub scan_step: Duration,
}

impl Default for MaxElevationOpts {
    fn default() -> Self {
        Self {
            scan_step: Duration::seconds(10),
        }
    }
}

/// Iterator over satellite passes visible to an observer within a time interval.
///
/// Created by [`Predictor::transits_iter`](crate::Predictor::transits_iter).
#[must_use = "iterators are lazy and do nothing unless consumed"]
#[derive(Debug, Clone)]
pub struct TransitIter {
    inner: WindowIter<ElevationAboveMin, ThresholdStep>,
}

impl TransitIter {
    /// Scan `interval` for passes above `min_elevation` radians. Prefer
    /// [`Predictor::transits_iter`](crate::Predictor::transits_iter), which
    /// takes either angle unit and supplies the defaults.
    pub fn new(
        predictor: Predictor,
        observer: impl Into<GeodeticPoint>,
        interval: impl time::IntervalRange,
        min_elevation: f64,
        opts: TransitIterOpts<'_>,
        refinement: Refinement,
    ) -> Self {
        let mut builder = WindowIter::builder()
            .interval(interval)
            .event_function(ElevationAboveMin {
                predictor,
                observer: observer.into(),
                min_elevation,
                horizon_mask: opts.horizon_mask.cloned(),
            })
            .step(ThresholdStep {
                min: opts.min_step.max(MIN_POSITIVE_STEP),
                max: opts.max_step.max(MIN_POSITIVE_STEP),
            })
            .walk_step(opts.walk_step)
            .max_window_duration(opts.max_transit_duration)
            .refinement(refinement);
        if !opts.skip_leading_partial {
            builder = builder.include_leading_partial();
        }
        if opts.clamp_to_interval {
            builder = builder.clamp_to_interval();
        }
        let inner = builder.build().expect("interval is always supplied");
        Self { inner }
    }
}

impl Iterator for TransitIter {
    type Item = Result<Transit>;

    fn next(&mut self) -> Option<Self::Item> {
        Some(self.inner.next()?.map(|window| {
            let transit = Transit::new(window.start, window.end);
            tracing::debug!(aos = %transit.start, los = %transit.end, "transit detected");
            transit
        }))
    }
}

impl Predictor {
    /// Calculate all of the transits visible to the observer.
    ///
    /// `min_elevation` is the minimum elevation above the horizon — pass a
    /// [`Degrees`](crate::Degrees) or [`Radians`] value directly.
    ///
    /// Returns an iterator over transits.
    pub fn transits_iter(
        &self,
        observer: impl Into<GeodeticPoint>,
        interval: impl IntervalRange,
        min_elevation: impl Into<Radians>,
    ) -> TransitIter {
        self.transits_iter_with_opts(
            observer,
            interval,
            min_elevation,
            TransitIterOpts::default(),
            self.refinement,
        )
    }

    /// Like [`Predictor::transits_iter`], but with a customized root-finder
    /// configuration and coarse-scan/window-walk tuning. See [`Refinement`]
    /// and [`TransitIterOpts`].
    pub fn transits_iter_with_opts(
        &self,
        observer: impl Into<GeodeticPoint>,
        interval: impl IntervalRange,
        min_elevation: impl Into<Radians>,
        opts: TransitIterOpts<'_>,
        refinement: Refinement,
    ) -> TransitIter {
        TransitIter::new(
            self.clone(),
            observer,
            interval,
            min_elevation.into().to_f64(),
            opts,
            refinement,
        )
    }

    /// Detect whether a transit is in progress at time `t`.
    ///
    /// `min_elevation` is the minimum elevation above the horizon — pass a
    /// [`Degrees`](crate::Degrees) or [`Radians`] value directly.
    ///
    /// If the satellite is below `min_elevation` at `t`, returns
    /// `Ok(None)`. Otherwise, walks backward and forward from `t` using
    /// [`TransitIterOpts::default`]'s `walk_step` to find the AoS and LoS
    /// crossings, refining each with the bracketed hybrid solver
    /// ([`Refinement`]) to millisecond accuracy — see `detect_window`, the
    /// primitive this is a thin wrapper over.
    ///
    /// Returns [`Error::Detect`](crate::Error::Detect) if the transit is
    /// longer than [`TransitIterOpts::default`]'s `max_transit_duration`.
    pub fn detect_transit(
        &self,
        t: DateTime<Utc>,
        observer: impl Into<GeodeticPoint>,
        min_elevation: impl Into<Radians>,
    ) -> Result<Option<Transit>> {
        self.detect_transit_with_opts(t, observer, min_elevation, TransitIterOpts::default())
    }

    /// Like [`Predictor::detect_transit`], but with a customized walk step
    /// and max transit duration. Only [`TransitIterOpts::walk_step`],
    /// [`TransitIterOpts::max_transit_duration`] and
    /// [`TransitIterOpts::horizon_mask`] are used — the other fields don't
    /// apply to this single-point detection.
    pub fn detect_transit_with_opts(
        &self,
        t: DateTime<Utc>,
        observer: impl Into<GeodeticPoint>,
        min_elevation: impl Into<Radians>,
        opts: TransitIterOpts<'_>,
    ) -> Result<Option<Transit>> {
        let mut f = ElevationAboveMin {
            predictor: self.clone(),
            observer: observer.into(),
            min_elevation: min_elevation.into().to_f64(),
            horizon_mask: opts.horizon_mask.cloned(),
        };
        let window = detect::detect_window(
            &mut f,
            t,
            opts.walk_step,
            opts.max_transit_duration,
            &self.refinement,
        )?;
        Ok(window.map(|w| {
            let transit = Transit::new(w.start, w.end);
            tracing::debug!(aos = %transit.start, los = %transit.end, "transit detected");
            transit
        }))
    }

    /// Find the peak elevation of the satellite over an observer within a time interval.
    ///
    /// The event function is the elevation rate, and interior peaks are its
    /// falling zero crossings (ascending → descending), refined with the
    /// bracketed hybrid solver ([`Refinement`]). The global maximum over the
    /// interval is attained either at one of these interior peaks or at an
    /// interval boundary, so every candidate — each falling crossing plus
    /// both endpoints — is compared and the highest returned.
    // `EventIter` is only public under the `generics` feature; linking to it
    // unconditionally makes this public doc link to a private item.
    #[cfg_attr(feature = "generics", doc = "")]
    #[cfg_attr(feature = "generics", doc = "Built on [`EventIter`].")]
    pub fn max_elevation(
        &self,
        interval: impl IntervalRange,
        observer: impl Into<GeodeticPoint>,
    ) -> Result<(DateTime<Utc>, Observation)> {
        self.max_elevation_with_opts(interval, observer, MaxElevationOpts::default())
    }

    /// Like [`Predictor::max_elevation`], but with a customized scan step.
    /// See [`MaxElevationOpts`].
    pub fn max_elevation_with_opts(
        &self,
        interval: impl IntervalRange,
        observer: impl Into<GeodeticPoint>,
        opts: MaxElevationOpts,
    ) -> Result<(DateTime<Utc>, Observation)> {
        let observer = observer.into();
        let start_t = interval.start();
        let end_t = interval.end();

        let crossings = EventIter::builder()
            .interval(interval)
            // Check for crossings when elevation rate is zero
            .function(|t| {
                Ok(Some(
                    self.propagate(t)?
                        .to_ecef(t)
                        .to_enu(observer)
                        .elevation_and_rate()
                        .1,
                ))
            })
            .step(FixedStep(opts.scan_step.max(MIN_POSITIVE_STEP)))
            .refinement(self.refinement)
            .build()
            .expect("interval is always supplied");

        let (peak_t, obs) = crossings
            // Only consider ascending -> descending crossings
            .filter_map(|c| match c {
                Ok(c) if c.direction == Direction::Falling => Some(Ok(c.time)),
                Ok(_) => None,
                Err(e) => Some(Err(e)),
            })
            // Add start and end times, in case there are no crossings within the interval
            .chain([Ok(start_t), Ok(end_t)])
            // Calculate elevation at each time
            .map(|t| -> Result<_> {
                let t = t?;
                Ok((t, self.observe_at(t, observer)?))
            })
            .collect::<Result<Vec<_>>>()?
            .into_iter()
            // Find max elevation
            .max_by(|a, b| a.1.elevation.total_cmp(&b.1.elevation))
            .expect("candidates always include the interval endpoints");

        tracing::debug!(
            time = %peak_t,
            elevation_deg = obs.elevation.degrees(),
            "peak elevation found"
        );
        Ok((peak_t, obs))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Degrees;

    fn mask(points: &[(f64, f64)]) -> HorizonMask {
        let p: Vec<_> = points
            .iter()
            .map(|&(a, e)| (Degrees(a), Degrees(e)))
            .collect();
        HorizonMask::from_slice(&p).unwrap()
    }

    fn at(m: &HorizonMask, az: f64) -> f64 {
        m.elevation_at(Degrees(az)).degrees()
    }

    #[test]
    fn test_interpolates_between_points() {
        let m = mask(&[(0.0, 0.0), (90.0, 30.0), (180.0, 30.0)]);
        assert!((at(&m, 45.0) - 15.0).abs() < 1e-9);
        assert!((at(&m, 90.0) - 30.0).abs() < 1e-9);
    }

    #[test]
    fn test_wraps_across_north_and_normalises_azimuth() {
        let m = mask(&[(10.0, 10.0), (350.0, 30.0)]);
        // 350° → 10° is 20° wide, so north (360°) is halfway.
        assert!((at(&m, 0.0) - 20.0).abs() < 1e-9);
        assert!((at(&m, 5.0) - 15.0).abs() < 1e-9);
        assert!((at(&m, -10.0) - 30.0).abs() < 1e-9);
        assert!((at(&m, 370.0) - 10.0).abs() < 1e-9);
    }

    #[test]
    fn test_single_point_is_constant_and_input_order_is_free() {
        assert!((at(&mask(&[(200.0, 12.0)]), 77.0) - 12.0).abs() < 1e-9);
        assert_eq!(
            mask(&[(180.0, 5.0), (0.0, 1.0), (90.0, 3.0)]),
            mask(&[(0.0, 1.0), (90.0, 3.0), (180.0, 5.0)])
        );
    }

    #[test]
    fn test_from_slice_rejects_bad_input() {
        let d = |a, e| (Degrees(a), Degrees(e));
        for pts in [
            vec![],
            vec![d(f64::NAN, 1.0)],
            vec![d(1.0, f64::INFINITY)],
            vec![d(10.0, 1.0), d(370.0, 2.0)],
        ] {
            assert!(matches!(
                HorizonMask::from_slice(&pts),
                Err(Error::InvalidHorizonMask(_))
            ));
        }
    }
}
