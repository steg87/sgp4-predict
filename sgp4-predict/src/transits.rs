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
    angle::{Degrees, Radians},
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
    /// Acquisition of Signal: when the satellite rises above `min_elevation`
    /// (or the horizon mask).
    pub start: DateTime<Utc>,
    /// Loss of Signal: when the satellite drops below `min_elevation` (or the
    /// horizon mask).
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
}

impl EventFunction for ElevationAboveMin {
    fn sample(&mut self, t: DateTime<Utc>) -> Result<Option<Sample>> {
        let (el, el_rate) = self
            .predictor
            .propagate(t)?
            .to_ecef(t)
            .to_enu(self.observer)
            .elevation_and_rate();
        Ok(Some(Sample {
            time: t,
            value: el - self.min_elevation,
            rate: Some(el_rate),
        }))
    }
}

/// Event function: the satellite's elevation above a [`HorizonMask`] at its
/// azimuth. A flat mask reports the elevation rate; any other has no rate,
/// since the threshold moves with azimuth, and the bracketed solver needs none.
#[derive(Debug, Clone)]
pub(crate) struct ElevationAboveMask {
    predictor: Predictor,
    observer: GeodeticPoint,
    mask: HorizonMask,
}

impl EventFunction for ElevationAboveMask {
    fn sample(&mut self, t: DateTime<Utc>) -> Result<Option<Sample>> {
        let enu = self
            .predictor
            .propagate(t)?
            .to_ecef(t)
            .to_enu(self.observer);
        let (el, el_rate) = enu.elevation_and_rate();
        let flat = self.mask.segments.is_empty();
        // The mask never dips below its floor, so the azimuth is only needed above it.
        // That makes the value jump at the floor: it is right in sign only, which
        // is all bracketing reads, so it must not drive a rate-based step.
        let threshold = if flat || el <= self.mask.floor {
            self.mask.floor
        } else {
            self.mask.at(enu.azimuth())
        };
        Ok(Some(Sample {
            time: t,
            value: el - threshold,
            rate: flat.then_some(el_rate),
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
/// Pass a mask wherever a `min_elevation` is taken; a plain [`Degrees`] or
/// [`Radians`] converts to a flat one.
///
/// Passes are found against the mask's lowest point first, then sampled every
/// [`TransitIterOpts::min_step`] against the full mask, so a gap in the mask
/// crossed faster than that step can be missed.
///
/// ```
/// # use sgp4_predict::{Degrees, HorizonMask};
/// let mask = HorizonMask::new([
///     (Degrees(0.0), Degrees(5.0)),
///     (Degrees(90.0), Degrees(25.0)),
///     (Degrees(180.0), Degrees(5.0)),
/// ])?
/// .with_floor(Degrees(10.0));
/// assert_eq!(mask.elevation_at(Degrees(270.0)).degrees().round(), 10.0);
/// assert_eq!(mask.elevation_at(Degrees(90.0)).degrees().round(), 25.0);
/// # Ok::<(), sgp4_predict::Error>(())
/// ```
#[derive(Debug, Clone, PartialEq)]
pub struct HorizonMask {
    floor: f64,
    /// The highest point; at or below `floor`, the mask is flat.
    peak: f64,
    segments: Vec<Segment>,
}

impl From<Radians> for HorizonMask {
    fn from(min_elevation: Radians) -> Self {
        let floor = min_elevation.to_f64();
        Self {
            floor,
            peak: floor,
            segments: Vec::new(),
        }
    }
}

impl From<Degrees> for HorizonMask {
    fn from(min_elevation: Degrees) -> Self {
        Radians::from(min_elevation).into()
    }
}

impl From<&HorizonMask> for HorizonMask {
    fn from(mask: &HorizonMask) -> Self {
        mask.clone()
    }
}

impl HorizonMask {
    /// Build a mask from `(azimuth, elevation)` points in degrees, in any order.
    ///
    /// Azimuths may use any range spanning at most one turn, such as 0° to 360°
    /// or −180° to 180°: the smallest listed azimuth starts the turn and the
    /// largest ends it. Two points at the same azimuth make a vertical edge: the
    /// first listed is the elevation approached clockwise, the second the one it
    /// steps to. Where the turn closes on itself, as 0° and 360° do, the point
    /// that ends the turn is the one approached clockwise.
    ///
    /// Returns [`Error::InvalidHorizonMask`] if `points` is empty, holds a
    /// non-finite value, spans more than 360° of azimuth, or has more than two
    /// points at one azimuth.
    pub fn new(points: impl IntoIterator<Item = (Degrees, Degrees)>) -> Result<Self> {
        let bad = |msg: &str| Err(Error::InvalidHorizonMask(msg.into()));
        let mut pts: Vec<(f64, f64)> = points
            .into_iter()
            // `+ 0.0` makes -0° equal to 0°, which `total_cmp` would sort first.
            .map(|(a, e)| (a.0 + 0.0, e.radians()))
            .collect();
        if pts.is_empty() {
            return bad("no points");
        }
        if pts.iter().any(|(a, e)| !a.is_finite() || !e.is_finite()) {
            return bad("non-finite value");
        }
        let (lo, hi) = pts
            .iter()
            .fold((f64::INFINITY, f64::NEG_INFINITY), |(lo, hi), p| {
                (lo.min(p.0), hi.max(p.0))
            });
        if hi - lo > 360.0 {
            return bad("azimuths span more than 360°");
        }
        // Normalised in degrees first, so 360° and 0° compare equal exactly.
        let wrapped = |a: f64| wrap(Degrees(a).normalized().radians());
        // By azimuth. Where two meet, the larger listed one ends the turn (360°
        // before 0°, 180° before −180°), so it is the elevation approached
        // clockwise and sorts first. Stable, so an edge listed at one azimuth
        // keeps its order.
        pts.sort_by(|a, b| {
            wrapped(a.0)
                .total_cmp(&wrapped(b.0))
                .then(b.0.total_cmp(&a.0))
        });
        for p in &mut pts {
            p.0 = wrapped(p.0);
        }
        if pts.windows(3).any(|w| w[0].0 == w[2].0) {
            return bad("more than two points at one azimuth");
        }
        let n = pts.len();
        let segments = (0..n)
            // An edge's first point only ends the piece before it.
            .filter(|&i| pts.get(i + 1).is_none_or(|p| p.0 != pts[i].0))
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
        // Linear between points, so its points bound it.
        let floor = pts.iter().map(|p| p.1).fold(f64::INFINITY, f64::min);
        let peak = pts.iter().map(|p| p.1).fold(f64::NEG_INFINITY, f64::max);
        Ok(Self {
            floor,
            peak,
            segments,
        }
        .flatten_if_level())
    }

    /// Raise the mask to at least `min_elevation` everywhere.
    #[must_use]
    pub fn with_floor(mut self, min_elevation: impl Into<Radians>) -> Self {
        self.floor = self.floor.max(min_elevation.into().to_f64());
        self.flatten_if_level()
    }

    /// Drop the segments of a mask its floor covers, so it takes the flat path.
    fn flatten_if_level(mut self) -> Self {
        if self.peak <= self.floor {
            self.peak = self.floor;
            self.segments.clear();
        }
        self
    }

    /// The mask elevation at `azimuth`.
    #[must_use]
    pub fn elevation_at(&self, azimuth: impl Into<Radians>) -> Radians {
        Radians(self.at(azimuth.into().to_f64()))
    }

    fn at(&self, azimuth: f64) -> f64 {
        let Some(&last) = self.segments.last() else {
            return self.floor;
        };
        let mut a = wrap(azimuth);
        let i = self.segments.partition_point(|s| s.az <= a);
        // Before the first point, the last piece is still running.
        let seg = match i.checked_sub(1) {
            Some(i) => self.segments[i],
            None => {
                a += TAU;
                last
            }
        };
        self.floor.max(seg.el + seg.slope * (a - seg.az))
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
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TransitIterOpts {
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
}

impl Default for TransitIterOpts {
    fn default() -> Self {
        Self {
            min_step: Duration::seconds(10),
            max_step: Duration::minutes(10),
            walk_step: Duration::seconds(30),
            max_transit_duration: Duration::hours(1),
            skip_leading_partial: true,
            clamp_to_interval: false,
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
    /// Passes above the mask's floor. Every visible stretch lies inside one,
    /// since the mask is never lower than its floor.
    inner: WindowIter<ElevationAboveMin, ThresholdStep>,
    /// For a mask that varies with azimuth: the event function, re-scanned at a
    /// fixed step over each floor pass. `ThresholdStep` cannot be used for it:
    /// it assumes a stationary threshold, and steps past a pass that clears
    /// the mask after culminating behind it.
    masked: Option<(ElevationAboveMask, Duration, Refinement)>,
    sub: Option<WindowIter<ElevationAboveMask, FixedStep>>,
}

impl TransitIter {
    /// Scan `interval` for passes above `min_elevation`. Prefer
    /// [`Predictor::transits_iter`](crate::Predictor::transits_iter), which
    /// supplies the defaults.
    pub fn new(
        predictor: Predictor,
        observer: impl Into<GeodeticPoint>,
        interval: impl time::IntervalRange,
        min_elevation: HorizonMask,
        opts: TransitIterOpts,
        refinement: Refinement,
    ) -> Self {
        let observer = observer.into();
        let floor = min_elevation.floor;
        let masked = (!min_elevation.segments.is_empty()).then(|| {
            let f = ElevationAboveMask {
                predictor: predictor.clone(),
                observer,
                mask: min_elevation,
            };
            (f, opts.min_step.max(MIN_POSITIVE_STEP), refinement)
        });
        let mut builder = WindowIter::builder()
            .interval(interval)
            .event_function(ElevationAboveMin {
                predictor,
                observer,
                min_elevation: floor,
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
        Self {
            inner,
            masked,
            sub: None,
        }
    }
}

impl Iterator for TransitIter {
    type Item = Result<Transit>;

    fn next(&mut self) -> Option<Self::Item> {
        let window = loop {
            if let Some(w) = self.sub.as_mut().and_then(Iterator::next) {
                break w;
            }
            let pass = match self.inner.next()? {
                Ok(pass) => pass,
                Err(e) => return Some(Err(e)),
            };
            let Some((f, step, refinement)) = &self.masked else {
                break Ok(pass);
            };
            self.sub = Some(
                WindowIter::builder()
                    .interval(pass)
                    .event_function(f.clone())
                    .step(FixedStep(*step))
                    .walk_step(*step)
                    .refinement(*refinement)
                    .include_leading_partial()
                    .clamp_to_interval()
                    .build()
                    .expect("interval is always supplied"),
            );
        };
        Some(window.map(|window| {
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
    /// [`Degrees`] or [`Radians`] value directly, or a
    /// [`HorizonMask`] (`&mask`) for one that varies with azimuth.
    ///
    /// Returns an iterator over transits.
    pub fn transits_iter(
        &self,
        observer: impl Into<GeodeticPoint>,
        interval: impl IntervalRange,
        min_elevation: impl Into<HorizonMask>,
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
        min_elevation: impl Into<HorizonMask>,
        opts: TransitIterOpts,
        refinement: Refinement,
    ) -> TransitIter {
        TransitIter::new(
            self.clone(),
            observer,
            interval,
            min_elevation.into(),
            opts,
            refinement,
        )
    }

    /// Detect whether a transit is in progress at time `t`.
    ///
    /// `min_elevation` is the minimum elevation above the horizon — pass a
    /// [`Degrees`] or [`Radians`] value directly, or a
    /// [`HorizonMask`] (`&mask`) for one that varies with azimuth.
    ///
    /// If the satellite is below `min_elevation` at `t`, returns
    /// `Ok(None)`. Otherwise, walks backward and forward from `t` using
    /// [`TransitIterOpts::default`]'s `walk_step` to find the AoS and LoS
    /// crossings, refining each with the bracketed hybrid solver
    /// ([`Refinement`]) to millisecond accuracy — see `detect_window`, the
    /// primitive this is a thin wrapper over.
    ///
    /// Returns [`Error::Detect`] if the transit is
    /// longer than [`TransitIterOpts::default`]'s `max_transit_duration`.
    pub fn detect_transit(
        &self,
        t: DateTime<Utc>,
        observer: impl Into<GeodeticPoint>,
        min_elevation: impl Into<HorizonMask>,
    ) -> Result<Option<Transit>> {
        self.detect_transit_with_opts(t, observer, min_elevation, TransitIterOpts::default())
    }

    /// Like [`Predictor::detect_transit`], but with a customized walk step
    /// and max transit duration. Only [`TransitIterOpts::walk_step`] and
    /// [`TransitIterOpts::max_transit_duration`] are used — the other fields
    /// don't apply to this single-point detection.
    pub fn detect_transit_with_opts(
        &self,
        t: DateTime<Utc>,
        observer: impl Into<GeodeticPoint>,
        min_elevation: impl Into<HorizonMask>,
        opts: TransitIterOpts,
    ) -> Result<Option<Transit>> {
        let mut f = ElevationAboveMask {
            predictor: self.clone(),
            observer: observer.into(),
            mask: min_elevation.into(),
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

    fn mask(points: &[(f64, f64)]) -> HorizonMask {
        HorizonMask::new(points.iter().map(|&(a, e)| (Degrees(a), Degrees(e)))).unwrap()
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
        assert!((at(&HorizonMask::from(Degrees(7.0)), 77.0) - 7.0).abs() < 1e-9);
        assert_eq!(
            mask(&[(180.0, 5.0), (0.0, 1.0), (90.0, 3.0)]),
            mask(&[(0.0, 1.0), (90.0, 3.0), (180.0, 5.0)])
        );
    }

    #[test]
    fn test_repeated_azimuth_is_a_vertical_edge() {
        // Flat at 0° up to 90°, stepping to 40° there, back to 0° at 180°.
        let m = mask(&[(0.0, 0.0), (90.0, 0.0), (90.0, 40.0), (180.0, 0.0)]);
        assert!((at(&m, 89.9) - 0.0).abs() < 1e-9);
        assert!((at(&m, 90.0) - 40.0).abs() < 1e-9);
        assert!((at(&m, 135.0) - 20.0).abs() < 1e-9);
        // A closing 360° point equal to the 0° one is harmless.
        let m = mask(&[(0.0, 5.0), (180.0, 25.0), (360.0, 5.0)]);
        assert!((at(&m, 90.0) - 15.0).abs() < 1e-9);
        assert!((at(&m, 270.0) - 15.0).abs() < 1e-9);
    }

    #[test]
    fn test_point_closing_the_turn_is_approached_clockwise() {
        // 0–360°: the 360° point ends the turn, so north steps from 25° to 5°.
        let m = mask(&[(0.0, 5.0), (180.0, 5.0), (360.0, 25.0)]);
        assert!((at(&m, 0.0) - 5.0).abs() < 1e-9);
        assert!((at(&m, 90.0) - 5.0).abs() < 1e-9);
        assert!((at(&m, 270.0) - 15.0).abs() < 1e-9);
        assert!((at(&m, 359.0) - (25.0 - 20.0 / 180.0)).abs() < 1e-9);
        // ±180°: the 180° point ends the turn, so south steps from 5° to 25°.
        let m = mask(&[(-180.0, 25.0), (0.0, 5.0), (180.0, 5.0)]);
        assert!((at(&m, 90.0) - 5.0).abs() < 1e-9);
        assert!((at(&m, 180.0) - 25.0).abs() < 1e-9);
        assert!((at(&m, 270.0) - 15.0).abs() < 1e-9);
        // A lone closing pair: one ramp all the way round.
        let m = mask(&[(0.0, 5.0), (360.0, 25.0)]);
        assert!((at(&m, 0.5) - (5.0 + 20.0 * 0.5 / 360.0)).abs() < 1e-9);
        assert!((at(&m, 359.0) - (5.0 + 20.0 * 359.0 / 360.0)).abs() < 1e-9);
        let m = mask(&[(-180.0, 5.0), (180.0, 25.0)]);
        assert!((at(&m, 180.5) - (5.0 + 20.0 * 0.5 / 360.0)).abs() < 1e-9);
        assert!((at(&m, 90.0) - 20.0).abs() < 1e-9);
        // -0° is 0°, so the two keep their listed order as an edge.
        let m = mask(&[(-0.0, 10.0), (0.0, 20.0), (180.0, 20.0)]);
        assert!((at(&m, 0.0) - 20.0).abs() < 1e-9);
        assert!((at(&m, 359.0) - (10.0 + 10.0 / 180.0)).abs() < 1e-9);
    }

    #[test]
    fn test_mask_no_higher_than_its_floor_is_flat() {
        let flat = |deg| HorizonMask::from(Degrees(deg));
        assert_eq!(mask(&[(200.0, 12.0)]), flat(12.0));
        assert_eq!(mask(&[(0.0, 12.0), (90.0, 12.0)]), flat(12.0));
        let m = mask(&[(0.0, 0.0), (90.0, 5.0)]);
        assert_eq!(m.clone().with_floor(Degrees(10.0)), flat(10.0));
        assert!(!m.with_floor(Degrees(3.0)).segments.is_empty());
    }

    #[test]
    fn test_new_rejects_bad_input() {
        let d = |a, e| (Degrees(a), Degrees(e));
        for pts in [
            vec![],
            vec![d(f64::NAN, 1.0)],
            vec![d(1.0, f64::INFINITY)],
            vec![d(0.0, 1.0), d(0.0, 2.0), d(360.0, 3.0)],
            vec![d(10.0, 1.0), d(370.5, 2.0)],
        ] {
            assert!(matches!(
                HorizonMask::new(pts),
                Err(Error::InvalidHorizonMask(_))
            ));
        }
    }
}
