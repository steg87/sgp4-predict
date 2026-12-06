use pyo3::prelude::*;
use pyo3_stub_gen::derive::{gen_stub_pyclass, gen_stub_pymethods};
use sgp4_predict::Degrees;

use crate::errors::to_py_err;

/// A ground station's obstruction profile: the minimum elevation at each
/// azimuth, linearly interpolated between points and wrapping across north.
///
/// `points` are `(azimuth_deg, elevation_deg)` pairs in any order, azimuth
/// clockwise from north. Two points at the same azimuth make a vertical edge:
/// the first listed is the elevation approached clockwise, the second the one
/// it steps to. Raises `ValueError` for no points, a non-finite value, or more
/// than two points at one azimuth.
///
/// Pass it as `horizon_mask` to `Predictor.transits_iter` or `detect_transit`.
#[gen_stub_pyclass]
#[pyclass(eq, frozen, from_py_object, module = "sgp4_predict._sgp4_predict")]
#[derive(Debug, Clone, PartialEq)]
pub struct HorizonMask {
    pub(crate) inner: sgp4_predict::HorizonMask,
}

#[gen_stub_pymethods]
#[pymethods]
impl HorizonMask {
    #[new]
    fn new(points: Vec<(f64, f64)>) -> PyResult<Self> {
        let points: Vec<_> = points
            .into_iter()
            .map(|(a, e)| (Degrees(a), Degrees(e)))
            .collect();
        sgp4_predict::HorizonMask::from_slice(&points)
            .map(|inner| Self { inner })
            .map_err(to_py_err)
    }

    /// The mask elevation in degrees at `azimuth_deg`.
    fn elevation_at_deg(&self, azimuth_deg: f64) -> f64 {
        self.inner.elevation_at(Degrees(azimuth_deg)).degrees()
    }
}

/// `min_elevation_deg` alone, or raised to it everywhere on `mask`.
pub(crate) fn threshold(
    min_elevation_deg: f64,
    mask: Option<&HorizonMask>,
) -> sgp4_predict::HorizonMask {
    match mask {
        Some(m) => m.inner.clone().with_floor(Degrees(min_elevation_deg)),
        None => Degrees(min_elevation_deg).into(),
    }
}
