use chrono::{DateTime, Utc};
use pyo3::prelude::*;
use pyo3_stub_gen::derive::{gen_stub_pyclass, gen_stub_pyclass_enum};

/// Whether the satellite is sunlit or in Earth's shadow.
#[gen_stub_pyclass_enum]
#[pyclass(
    eq,
    eq_int,
    hash,
    frozen,
    from_py_object,
    module = "sgp4_predict._sgp4_predict"
)]
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
// `eq_int` exposes the discriminants, so a new variant goes last to keep the
// existing integer values.
pub enum IlluminationState {
    /// The satellite is illuminated by the Sun.
    Sunlit,
    /// The Sun is fully hidden by Earth: the umbra under
    /// `ShadowModel.Conical`, the shadow cylinder under
    /// `ShadowModel.Cylindrical`.
    Eclipse,
    /// The Sun is partly hidden by Earth. Only `ShadowModel.Conical`
    /// reports it.
    Penumbra,
}

impl From<sgp4_predict::IlluminationState> for IlluminationState {
    fn from(state: sgp4_predict::IlluminationState) -> Self {
        match state {
            sgp4_predict::IlluminationState::Sunlit => Self::Sunlit,
            sgp4_predict::IlluminationState::Penumbra => Self::Penumbra,
            sgp4_predict::IlluminationState::Eclipse => Self::Eclipse,
        }
    }
}

/// The Earth shadow model used for illumination. Set it with
/// `Predictor.with_shadow_model`; the default is `Cylindrical`.
#[gen_stub_pyclass_enum]
#[pyclass(
    eq,
    eq_int,
    hash,
    frozen,
    from_py_object,
    module = "sgp4_predict._sgp4_predict"
)]
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum ShadowModel {
    /// Earth's shadow is a cylinder of one Earth radius along the anti-Sun
    /// axis. Never reports `IlluminationState.Penumbra`.
    Cylindrical,
    /// Earth's shadow is the dual cone cast by the Sun's disc: an umbra,
    /// where the Sun is fully hidden, inside a penumbra, where it is
    /// partly hidden.
    Conical,
}

impl From<ShadowModel> for sgp4_predict::ShadowModel {
    fn from(model: ShadowModel) -> Self {
        match model {
            ShadowModel::Cylindrical => Self::Cylindrical,
            ShadowModel::Conical => Self::Conical,
        }
    }
}

/// A contiguous window of constant illumination state.
#[gen_stub_pyclass]
#[pyclass(eq, hash, frozen, module = "sgp4_predict._sgp4_predict")]
#[derive(Debug, PartialEq, Eq, Hash)]
pub struct Illumination {
    pub start: DateTime<Utc>,
    pub end: DateTime<Utc>,
    pub state: IlluminationState,
}

crate::types::window::window_pymethods! {
    Illumination,
    start: "Start of the illumination window (UTC).",
    end: "End of the illumination window (UTC).",
    duration_seconds: "Duration of the window in seconds.",

    /// Illumination state (Sunlit, Penumbra or Eclipse).
    #[getter]
    fn state(&self) -> IlluminationState {
        self.state
    }

    fn __repr__(&self) -> String {
        format!(
            "Illumination(state={:?}, start={}, end={})",
            self.state, self.start, self.end,
        )
    }
}
