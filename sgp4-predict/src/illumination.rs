//! Satellite illumination (sunlit/penumbra/eclipse) detection and iteration.
//!
//! Two Earth shadow models are available, chosen with
//! [`Predictor::with_shadow_model`]; see [`ShadowModel`]. Shadow boundaries
//! are located with a fixed scan (60 seconds by default) and refined to
//! millisecond accuracy with the bracketed hybrid solver.
//!
//! [`IlluminationIter`] partitions the interval: every instant belongs to
//! exactly one window.
//!
//! [`Illumination`] implements [`IntervalRange`], so illumination windows
//! can be passed directly to prediction and observation iterators.
//!
//! [`IntervalRange`]: crate::IntervalRange

use chrono::{DateTime, Duration, Utc};

use crate::{
    Predictor, Result,
    detect::{EventFunction, FixedStep, MIN_POSITIVE_STEP, Sample, WindowIter},
    frames,
    frames::WGS84_A,
    roots::Refinement,
    time,
};

/// Tuning knobs for [`IlluminationIter`]'s coarse scan and window walk.
///
/// Pass a customised value to
/// [`Predictor::illumination_iter_with_opts`](crate::Predictor::illumination_iter_with_opts).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct IlluminationIterOpts {
    /// Fixed step used to scan for shadow-boundary crossings.
    pub step: Duration,
    /// Fixed step used to walk outward from a coarse sample to pin down a
    /// window's true start and end.
    pub walk_step: Duration,
    /// A shadow (an eclipse window, with its penumbra under
    /// [`ShadowModel::Conical`]) longer than this is reported as
    /// [`DetectError::WindowTooLong`](crate::DetectError::WindowTooLong).
    /// Sunlit windows are the gaps between shadows and are never bounded by
    /// this cap.
    pub max_window_duration: Duration,
}

impl Default for IlluminationIterOpts {
    fn default() -> Self {
        Self {
            step: Duration::seconds(60),
            walk_step: Duration::seconds(30),
            max_window_duration: Duration::hours(1),
        }
    }
}

/// The Earth shadow model used for illumination.
///
/// Set it with [`Predictor::with_shadow_model`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ShadowModel {
    /// Earth's shadow is a cylinder of one Earth radius along the anti-Sun
    /// axis. Never reports [`IlluminationState::Penumbra`].
    #[default]
    Cylindrical,
    /// Earth's shadow is the dual cone cast by the Sun's disc: an umbra,
    /// where the Sun is fully hidden, inside a penumbra, where it is
    /// partly hidden.
    Conical,
}

/// Whether the satellite is in sunlight or in Earth's shadow.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum IlluminationState {
    /// The satellite is illuminated by the Sun.
    Sunlit,
    /// The Sun is partly hidden by Earth. Only [`ShadowModel::Conical`]
    /// reports it.
    Penumbra,
    /// The Sun is fully hidden by Earth: the umbra under
    /// [`ShadowModel::Conical`], the shadow cylinder under
    /// [`ShadowModel::Cylindrical`].
    Eclipse,
}

/// A contiguous window of constant illumination state.
///
/// Implements [`IntervalRange`](crate::IntervalRange), so it can be passed
/// directly to prediction and observation iterators, and
/// [`TimeWindow`](crate::TimeWindow) for
/// [`clip_to`](crate::TimeWindow::clip_to), which preserves the `state`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Illumination {
    /// Start of the window (inclusive).
    pub start: DateTime<Utc>,
    /// End of the window (exclusive).
    pub end: DateTime<Utc>,
    /// Illumination state throughout this window.
    pub state: IlluminationState,
}

impl time::IntervalRange for Illumination {
    fn start(&self) -> DateTime<Utc> {
        self.start
    }
    fn end(&self) -> DateTime<Utc> {
        self.end
    }
}

impl time::TimeWindow for Illumination {
    fn with_bounds(&self, start: DateTime<Utc>, end: DateTime<Utc>) -> Self {
        Self {
            start,
            end,
            ..*self
        }
    }
}

/// Which shadow region an event function is positive inside.
#[derive(Debug, Clone, Copy)]
enum Region {
    Cylinder,
    /// The conical penumbra and the umbra inside it.
    Shadow,
    Umbra,
}

/// Event function: positive inside `region`, negative outside it.
#[derive(Debug, Clone)]
pub(crate) struct ShadowFunction {
    predictor: Predictor,
    region: Region,
}

impl EventFunction for ShadowFunction {
    fn sample(&mut self, t: DateTime<Utc>) -> Result<Option<Sample>> {
        let p = self.predictor.propagate(t)?.position;
        let value = match self.region {
            Region::Cylinder => shadow_fn(p.x, p.y, p.z, t),
            Region::Shadow => conical_fns([p.x, p.y, p.z], t).0,
            Region::Umbra => conical_fns([p.x, p.y, p.z], t).1,
        };
        Ok(Some(Sample {
            time: t,
            value,
            rate: None,
        }))
    }
}

/// Iterator over sunlit, penumbra and eclipse windows within a time interval.
///
/// Scans with a fixed step (60 seconds by default) and refines
/// shadow-boundary crossings to millisecond accuracy. Under
/// [`ShadowModel::Conical`] each shadow is re-scanned over its own span, at
/// the finer of `step` and `walk_step`, to split it into penumbra and
/// eclipse; a shadow that never reaches the umbra is one penumbra window.
///
/// Windows that extend beyond the search interval are clamped to its boundaries:
/// the first window always starts at `interval.start` and the last always ends at
/// `interval.end`, regardless of when the illumination state actually changed.
#[derive(Debug, Clone)]
#[must_use = "iterators are lazy and do nothing unless consumed"]
pub struct IlluminationIter {
    /// Partition into sunlit and shadowed windows.
    outer: WindowIter<ShadowFunction, FixedStep>,
    /// Under [`ShadowModel::Conical`], the partition of the current shadow
    /// into penumbra and umbra.
    umbra: Option<WindowIter<ShadowFunction, FixedStep>>,
    predictor: Predictor,
    opts: IlluminationIterOpts,
    refinement: Refinement,
}

/// Partition `interval` by the sign of `region`'s event function.
fn partition(
    predictor: &Predictor,
    region: Region,
    interval: impl time::IntervalRange,
    opts: IlluminationIterOpts,
    refinement: Refinement,
) -> WindowIter<ShadowFunction, FixedStep> {
    WindowIter::builder()
        .interval(interval)
        .event_function(ShadowFunction {
            predictor: predictor.clone(),
            region,
        })
        .step(FixedStep(opts.step.max(MIN_POSITIVE_STEP)))
        .walk_step(opts.walk_step)
        .max_window_duration(opts.max_window_duration)
        .include_negative_windows()
        .include_leading_partial()
        .clamp_to_interval()
        .refinement(refinement)
        .build()
        .expect("interval is always supplied")
}

impl IlluminationIter {
    /// Partition `interval` into sunlit, penumbra and eclipse windows under
    /// `predictor`'s [`ShadowModel`]. Prefer
    /// [`Predictor::illumination_iter`](crate::Predictor::illumination_iter),
    /// which supplies the defaults.
    pub fn new(
        predictor: Predictor,
        interval: impl time::IntervalRange,
        opts: IlluminationIterOpts,
        refinement: Refinement,
    ) -> Self {
        let region = match predictor.shadow_model() {
            ShadowModel::Cylindrical => Region::Cylinder,
            ShadowModel::Conical => Region::Shadow,
        };
        Self {
            outer: partition(&predictor, region, interval, opts, refinement),
            umbra: None,
            predictor,
            opts,
            refinement,
        }
    }

    fn next_window(&mut self) -> Option<Result<Illumination>> {
        loop {
            if let Some(umbra) = &mut self.umbra {
                match umbra.next() {
                    Some(item) => {
                        return Some(item.map(|w| {
                            window(w, IlluminationState::Penumbra, IlluminationState::Eclipse)
                        }));
                    }
                    None => self.umbra = None,
                }
            }
            let w = match self.outer.next()? {
                Ok(w) => w,
                Err(e) => return Some(Err(e)),
            };
            if !w.positive || self.predictor.shadow_model() == ShadowModel::Cylindrical {
                return Some(Ok(window(
                    w,
                    IlluminationState::Sunlit,
                    IlluminationState::Eclipse,
                )));
            }
            // The umbra lies inside the penumbra cone, so a shadow window
            // partitioned by the umbra function is penumbra | eclipse. A
            // shadow is short, so it is scanned at the finer of the two steps.
            // ponytail: an umbra shorter than that step between two penumbra
            // samples is missed; only near-grazing geometry has one.
            let opts = IlluminationIterOpts {
                step: self.opts.step.min(self.opts.walk_step),
                ..self.opts
            };
            self.umbra = Some(partition(
                &self.predictor,
                Region::Umbra,
                w.start..w.end,
                opts,
                self.refinement,
            ));
        }
    }
}

/// An illumination window from a partition window, by its sign.
fn window(
    w: crate::detect::Window,
    negative: IlluminationState,
    positive: IlluminationState,
) -> Illumination {
    Illumination {
        start: w.start,
        end: w.end,
        state: if w.positive { positive } else { negative },
    }
}

impl Predictor {
    /// Set the Earth shadow model used by [`illumination_state`] and the
    /// illumination iterators. The default is [`ShadowModel::Cylindrical`].
    ///
    /// [`illumination_state`]: Predictor::illumination_state
    #[must_use = "returns a reconfigured Predictor; the receiver is unchanged"]
    pub fn with_shadow_model(mut self, shadow_model: ShadowModel) -> Self {
        self.shadow_model = shadow_model;
        self
    }

    /// The Earth shadow model currently in effect.
    #[must_use]
    pub fn shadow_model(&self) -> ShadowModel {
        self.shadow_model
    }

    /// Determine whether the satellite is sunlit, in penumbra or in eclipse
    /// at time t, under this predictor's [`ShadowModel`].
    pub fn illumination_state(&self, t: DateTime<Utc>) -> Result<IlluminationState> {
        let p = self.propagate(t)?.position;
        let (shadow, umbra) = match self.shadow_model {
            ShadowModel::Cylindrical => {
                let v = shadow_fn(p.x, p.y, p.z, t);
                (v, v)
            }
            ShadowModel::Conical => conical_fns([p.x, p.y, p.z], t),
        };
        Ok(if umbra >= 0.0 {
            IlluminationState::Eclipse
        } else if shadow >= 0.0 {
            IlluminationState::Penumbra
        } else {
            IlluminationState::Sunlit
        })
    }

    /// Detect all sunlit, penumbra and eclipse windows over a time interval,
    /// under this predictor's [`ShadowModel`].
    ///
    /// Returns an iterator over illumination windows, each clamped to the search
    /// interval. Scans in 60-second steps, refining shadow-boundary crossings
    /// to millisecond accuracy.
    pub fn illumination_iter(&self, interval: impl time::IntervalRange) -> IlluminationIter {
        self.illumination_iter_with_opts(interval, IlluminationIterOpts::default(), self.refinement)
    }

    /// Like [`Predictor::illumination_iter`], but with customized coarse-scan
    /// tuning and root-finder configuration. See [`IlluminationIterOpts`] and
    /// [`Refinement`].
    pub fn illumination_iter_with_opts(
        &self,
        interval: impl time::IntervalRange,
        opts: IlluminationIterOpts,
        refinement: Refinement,
    ) -> IlluminationIter {
        IlluminationIter::new(self.clone(), interval, opts, refinement)
    }
}

impl Iterator for IlluminationIter {
    type Item = Result<Illumination>;

    fn next(&mut self) -> Option<Self::Item> {
        Some(self.next_window()?.inspect(|illumination| {
            tracing::debug!(
                state = ?illumination.state,
                start = %illumination.start,
                end = %illumination.end,
                "illumination window"
            );
        }))
    }
}

/// Mean solar radius, metres.
const R_SUN: f64 = 6.957e8;

/// Evaluate the dual-cone shadow functions for a satellite position in TEME:
/// `(shadow, umbra)`, each positive inside its region and zero on its
/// boundary.
///
/// Seen from the satellite, the Sun's disc has angular radius `a`, Earth's
/// has `b`, and their centres are `c` apart. The discs overlap (penumbra or
/// umbra) when `c < a + b`, and Earth covers the Sun (umbra) when
/// `c < b − a`. An annular antumbra (`c < a − b`) needs `a > b`, which no
/// Earth orbit reaches.
// ponytail: spherical Earth of radius WGS84_A; oblateness moves the edges
// by about a second. An ellipsoidal limb is the upgrade.
fn conical_fns(p: [f64; 3], t: DateTime<Utc>) -> (f64, f64) {
    let sun = frames::sun_position_eci(t);
    let to_sun = [sun[0] - p[0], sun[1] - p[1], sun[2] - p[2]];
    let d_sun = (to_sun[0].powi(2) + to_sun[1].powi(2) + to_sun[2].powi(2)).sqrt();
    let r = (p[0].powi(2) + p[1].powi(2) + p[2].powi(2)).sqrt();

    let a = (R_SUN / d_sun).asin();
    let b = (WGS84_A / r).min(1.0).asin();
    let cos_c = -(p[0] * to_sun[0] + p[1] * to_sun[1] + p[2] * to_sun[2]) / (r * d_sun);
    let c = cos_c.clamp(-1.0, 1.0).acos();

    (a + b - c, b - a - c)
}

/// Evaluate the cylindrical-shadow scalar for a satellite position in TEME.
///
/// The cylindrical model treats Earth's shadow as an infinite cylinder of radius
/// `R_Earth` aligned with the Earth–Sun axis. A satellite is in eclipse when:
///   1. It is on the anti-Sun side of Earth (`d_sun < 0`), and
///   2. Its perpendicular distance from the shadow axis is less than `R_Earth`.
///
/// Returns:
///   - Negative: satellite is sunlit.
///   - Positive: satellite is in eclipse (shadow).
///   - Zero: shadow boundary.
fn shadow_fn(px: f64, py: f64, pz: f64, t: DateTime<Utc>) -> f64 {
    let sun = frames::sun_position_eci(t);
    let sun_mag = (sun[0].powi(2) + sun[1].powi(2) + sun[2].powi(2)).sqrt();
    let sun_hat = [sun[0] / sun_mag, sun[1] / sun_mag, sun[2] / sun_mag];

    let r_sq = px.powi(2) + py.powi(2) + pz.powi(2);
    // Projection of satellite position onto the Sun direction.
    let d_sun = px * sun_hat[0] + py * sun_hat[1] + pz * sun_hat[2];

    if d_sun >= 0.0 {
        // Satellite is on the same side as the Sun — always sunlit.
        // Return a strongly negative value (magnitude ≈ orbital altitude).
        return WGS84_A - r_sq.sqrt();
    }

    // Satellite is on the anti-Sun side: check perpendicular distance from shadow axis.
    let d_perp = (r_sq - d_sun * d_sun).max(0.0).sqrt();
    WGS84_A - d_perp // positive ⟹ eclipse, negative ⟹ sunlit
}

#[cfg(test)]
mod tests {
    use super::{WGS84_A, conical_fns, shadow_fn};
    use crate::frames::sun_position_eci;
    use chrono::{TimeZone, Utc};

    /// Normalise a 3-vector and return the unit vector.
    fn normalise(v: [f64; 3]) -> [f64; 3] {
        let mag = (v[0].powi(2) + v[1].powi(2) + v[2].powi(2)).sqrt();
        [v[0] / mag, v[1] / mag, v[2] / mag]
    }

    /// A vector perpendicular to `v`, found via cross product with (0, 0, 1)
    /// or (1, 0, 0) if v is nearly parallel to the z-axis.
    fn perpendicular(v: [f64; 3]) -> [f64; 3] {
        let cross = if v[2].abs() < 0.9 {
            [
                v[1] * 0.0 - v[2] * 0.0,
                v[2] * 1.0 - v[0] * 0.0,
                v[0] * 0.0 - v[1] * 1.0,
            ]
            // cross(v, z) = [vy*0 - vz*0, vz*1 - vx*0, vx*0 - vy*1] — simplified:
        } else {
            // cross(v, x) when v is near z-axis
            [0.0, v[2] * 1.0 - v[1] * 0.0, v[1] * 0.0 - v[2] * 0.0]
        };
        // cross(v, z_hat) = (vy, -vx, 0)
        let perp = if v[2].abs() < 0.9 {
            [-v[1], v[0], 0.0]
        } else {
            [0.0, -v[2], v[1]]
        };
        let _ = cross; // suppress unused warning from the first branch above
        normalise(perp)
    }

    #[test]
    fn test_shadow_fn_sunlit_sun_side() {
        // Satellite placed in the direction of the Sun at LEO altitude (d_sun > 0)
        // must always be sunlit (shadow_fn < 0).
        let t = Utc.with_ymd_and_hms(2024, 6, 21, 12, 0, 0).unwrap();
        let sun_hat = normalise(sun_position_eci(t));
        let r = 7_000_000.0_f64; // 7 000 km
        let sv = shadow_fn(sun_hat[0] * r, sun_hat[1] * r, sun_hat[2] * r, t);
        assert!(
            sv < 0.0,
            "satellite on sun-side should be sunlit (got {sv})"
        );
    }

    #[test]
    fn test_shadow_fn_eclipse_on_axis() {
        // Satellite placed directly behind Earth on the shadow axis (d_sun < 0,
        // d_perp = 0) must be in eclipse (shadow_fn > 0).
        let t = Utc.with_ymd_and_hms(2024, 6, 21, 12, 0, 0).unwrap();
        let sun_hat = normalise(sun_position_eci(t));
        let r = 7_000_000.0_f64;
        let sv = shadow_fn(-sun_hat[0] * r, -sun_hat[1] * r, -sun_hat[2] * r, t);
        assert!(
            sv > 0.0,
            "satellite on shadow axis should be in eclipse (got {sv})"
        );
    }

    #[test]
    fn test_shadow_fn_sunlit_outside_cylinder() {
        // Satellite on the anti-Sun side but displaced 2 Earth-radii laterally
        // from the shadow axis must be sunlit (d_perp > WGS84_A → shadow_fn < 0).
        let t = Utc.with_ymd_and_hms(2024, 6, 21, 12, 0, 0).unwrap();
        let sun_hat = normalise(sun_position_eci(t));
        let perp = perpendicular(sun_hat);

        let d_back = 1_000_000.0_f64; // 1 000 km behind Earth centre
        let d_lateral = 2.0 * WGS84_A; // twice Earth's radius — well outside the cylinder
        let px = -sun_hat[0] * d_back + perp[0] * d_lateral;
        let py = -sun_hat[1] * d_back + perp[1] * d_lateral;
        let pz = -sun_hat[2] * d_back + perp[2] * d_lateral;

        let sv = shadow_fn(px, py, pz, t);
        assert!(
            sv < 0.0,
            "satellite outside shadow cylinder should be sunlit (got {sv})"
        );
    }

    /// A point `d_back` behind Earth's centre on the anti-Sun axis, displaced
    /// `d_lateral` perpendicular to it.
    fn behind_earth(t: chrono::DateTime<Utc>, d_back: f64, d_lateral: f64) -> [f64; 3] {
        let sun_hat = normalise(sun_position_eci(t));
        let perp = perpendicular(sun_hat);
        std::array::from_fn(|i| -sun_hat[i] * d_back + perp[i] * d_lateral)
    }

    #[test]
    fn test_conical_regions() {
        let t = Utc.with_ymd_and_hms(2024, 6, 21, 12, 0, 0).unwrap();
        // 1000 km behind Earth the penumbra cone has widened by ~4.7 km past
        // one Earth radius and the umbra has narrowed by ~4.6 km.
        let cases = [
            ("on axis", behind_earth(t, 1.0e6, 0.0), true, true),
            (
                "umbra edge",
                behind_earth(t, 1.0e6, WGS84_A - 1.0e4),
                true,
                true,
            ),
            (
                "penumbra",
                behind_earth(t, 1.0e6, WGS84_A + 1.0e3),
                true,
                false,
            ),
            (
                "outside",
                behind_earth(t, 1.0e6, WGS84_A + 1.0e4),
                false,
                false,
            ),
            ("sun side", behind_earth(t, -7.0e6, 0.0), false, false),
        ];
        for (name, p, in_shadow, in_umbra) in cases {
            let (shadow, umbra) = conical_fns(p, t);
            assert_eq!(shadow > 0.0, in_shadow, "{name}: shadow = {shadow}");
            assert_eq!(umbra > 0.0, in_umbra, "{name}: umbra = {umbra}");
        }
    }
}
