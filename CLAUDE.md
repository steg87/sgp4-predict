# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## Commands

```bash
cargo test --all-targets --all-features  # all tests — note: this skips doctests
cargo test --doc --all-features          # doctests, including the library README
make lint                                # cargo fmt + clippy (matches CI and the pre-commit hook)
make test                                # full suite (matches CI and the pre-push hook)
```

**Always run `make lint` and `make test` after making changes.** CI enforces both. The remaining `make` targets are self-documenting in the `Makefile`.

The workspace has three crates: `sgp4-predict/` (the Rust library), `sgp4-predict-py/` (the Python bindings) and `sgp4-predict-cli/` (the `sgp4-predict` binary). Each carries its own `CLAUDE.md`, loaded when you work under it — **area-of-interest geometry (`aoi.rs`) is documented in `sgp4-predict/CLAUDE.md`, and its constraints are load-bearing; read it before touching `Area`, `Polygon`, `Rectangle` or `Circle`.**

## Architecture

A Rust library wrapping the `sgp4` crate to provide higher-level prediction and observation iterators for satellite passes.

### Entry point: `Predictor`

`Predictor` (in `lib.rs`) has one constructor, `Predictor::new<E: TryInto<Elements>>` where `E::Error: Into<Error>`. `Elements` (OMM), `Tle` and `&Tle` pass directly; a caller's own record type implements `TryFrom<&Mine> for Elements`. `From<Infallible> for Error` is what lets `Elements` itself satisfy the bound. `FromStr for Predictor` is a thin wrapper over `Tle`'s parser, for a raw 3-line string.

Every detection entry point has a `_with_opts` sibling taking an `XxxOpts`; the iterator ones also take a trailing `refinement: Refinement` (opts before refinement), while the one-shot methods (`detect_transit`, `max_elevation`) keep reading `self.refinement` implicitly. Each `XxxOpts`'s `Default` reproduces the entry point's prior hardcoded behaviour, and step-like fields are floored to 1 second (`MIN_POSITIVE_STEP` in each module) — a zero or negative step never advances the scan and would hang the iterator.

Refinement is threaded into the underlying `WindowIter`/`EventIter` builder at construction (`.refinement(refinement)`), not mutated afterwards: there is deliberately **no** post-construction `with_refinement` on these iterators. `Predictor::with_refinement` is different — it configures the `Predictor` before any iterator exists, and `Predictor::refinement()` reads it back.

### Iterator error handling (`fallible.rs`)

The iterators keep yielding `Result` rather than swallowing errors, because the two error classes
that reach `next()` want opposite handling. **Local**: `Roots::FailedToConverge`,
`Roots::Unbracketed`, `Detect::WindowTooLong` — one event failed to refine, and `DetectIter`
advances `current` before calling `detect_event`, so the scan is not wedged; skipping is right.
**Sticky**: `Error::Sgp4` is degenerate propagation state, deterministic in the elements and `t`, so
a decayed TLE fails at *every* sample. Blanket-skipping turns that into an empty iterator —
indistinguishable from "no passes this week", a silent no-op in scheduling code. Only the call site
knows which it can tolerate. Dropping `Result` is also a one-way door: an adapter is additive at any
time, error reporting cannot be added back.

`FallibleIter` is a blanket impl over `Iterator<Item = Result<T>>`, so every fallible iterator
gains it including the lifetime-parameterised ones, with no existing signature changed.

- **`Tolerate` counts _consecutive_ errors, resetting the run on any `Ok`.** This is the
  data-derived substitute for an `Error::is_transient()` classifier: an unbroken run of N failures
  is observed evidence the object is dead, so it degrades correctly for variants not yet added
  (`Error` is `#[non_exhaustive]`) and cannot mis-classify `Error::Custom`. `until_error` is
  `tolerate_errors(0)`.
- **`skip_errors`/`log_errors` reuse `OnError` through `fn(Error)` coercion**, not closures, so both
  return a nameable type and there is one skip-style struct rather than three.
- `skip_errors` duplicates `Iterator::flatten`, which also drops the `Err`s, and is kept anyway:
  `flatten` on a `Result` iterator reads like a bug. Prefer `skip_errors` at every call site —
  `tests/examples.rs` uses it throughout.
- `Tolerate` owns its terminating error and lends it back; hence the `&mut` iteration in the docs.

Deliberately absent: an `inspect_errors` that would let `log_errors` and `tolerate_errors` chain.
`Iterator::inspect` covers it in one line today.

### Generic detection (`detect.rs`, opt-in `generics` feature)

`detect.rs` (`EventIter`, `WindowIter`, `Detector`, `StepStrategy`, ...) powers the detection iterators internally, so the module always compiles — but its crate-root re-exports are gated behind the off-by-default `generics` feature to keep the everyday API surface small. `DetectError` stays exported unconditionally because the transit scan can surface it (`Error::Detect(WindowTooLong)`). `tests/detect.rs` is gated with `#![cfg(feature = "generics")]`; `make test` and `make lint` use `--all-features` so the gated code stays covered.

`EventFunction::sample` returns `Result<Option<Sample>>` rather than putting an `Option` on `Sample::value`: `StepStrategy::next_time` already takes `Option<&Sample>` for "no usable sample", so strategies are untouched and `value: None, rate: Some(_)` cannot be built. `None` reads as negative everywhere (`value_or_negative`) — it closes a window and, in `CrossingDetector`, counts as a falling or rising edge against a positive neighbour, and no edge against a negative one. `refine_crossing` hands the solver `-inf` for it: no rate and a NaN secant step make it bisect to the domain edge, so `solve` needs no change (`roots.rs` pins it; a failed refinement's `FailedToConverge.error` is then `inf`). The `ValueFn`/`RateFn` closures return `Option` too, so a closure can decline a sample without a hand-written `EventFunction`.

### Locations: `GeodeticPoint` and `Into`, not a trait

**There is exactly one type for a point on the Earth, and every method taking a location takes `impl Into<GeodeticPoint>`.** This replaced an `Observer` trait (three methods: `latitude`/`longitude`/`altitude`) and a `GroundObserver` struct that between them spelled the same three fields three times. A one-method trait yielding a `Copy` value _is_ `Into`; std already has it.

The payoff was deletion, not idiom. `Observer` was queried behind `&'a O` at every sample, which is the only reason `ObservationIter`, `TransitIter` and `ElevationAboveMin` were generic and lifetime-parameterised. Owning a `GeodeticPoint` by value removed the type parameters, six hand-written `Debug`/`Clone` impls, and two `ouroboros` self-referential structs in the Python bindings. The observer is now resolved **once, at construction** rather than per sample — faithful to the old trait's "a fixed point on Earth's surface" contract.

`to_enu` still recomputes `ecef_from_geodetic` and four `sin_cos` per sample. Caching those at iterator construction is now _possible_ (it was not, behind `&'a O`) but is not done: it needs an internal path separate from the public `to_enu`, and the gain is unmeasured against one SGP4 propagation per sample.

**There is no `TleRecord` trait.** `TryFrom<&Mine> for Elements` is the std spelling of the same thing, and the orphan rule allows it because `&Mine` is local. `Elements` is the single currency every constructor path ends in.

A caller with their own station type writes `From<&MyStation> for GeodeticPoint`; that is what a station name hangs off now, which is why `GroundObserver` was not kept for it. `From<&GeodeticPoint>` exists so `&point` also passes.

### Type-safe coordinate frames

`frames.rs` uses phantom marker structs (`Teme`, `Ecef`, `Enu`, `Lvlh`) to make frame tracking a compile-time guarantee; `StateVector<F>`, `Position<F>`, `Velocity<F>` and `UnitVector<F>` in `vectors.rs` are generic over frame, with conversions implemented on the concrete instantiations. `UnitVector` is a separate _kind_ from `Position` so a dimensionless direction cannot be mixed with a displacement in metres.

### Pointing and the LVLH frame

`TemeState::to_lvlh` expresses a target relative to the satellite in its local-vertical/local-horizontal triad, and `LvlhState::to_pointing` reduces that to a `Pointing`. The chain mirrors observation in the opposite direction: `TEME → ECEF → ENU → Observation` looking up, `TEME → LVLH → Pointing` looking down.

**The triad is built Z-first**: `Z = -r̂`, `Y = -(r × v)/|r × v|`, `X = Y × Z`. X coincides with the velocity vector only at zero eccentricity — defining X as `v̂` and orthogonalising Z off it tilts Z off true nadir by the flight-path angle. Building from Z and the orbit normal keeps nadir exact and lets X absorb the flight-path angle instead. Do not "simplify" to `X = v̂`.

**The frame is `Lvlh`, not `Body`.** It is the nadir-pointing _reference_ frame; it equals a bus's body frame only at zero attitude offset, which this crate does not model. A `Body` marker plus an `Attitude` rotation is the upgrade path.

**`Pointing::direction` is a unit vector, and the angles are derived.** An RF antenna or instrument pattern is indexed off its own _boresight_, which coincides with nadir only for a nadir-mounted payload; a unit vector composes with a mounting rotation, a nadir-referenced angle pair has to be undone first. `range` gives free-space path loss and `range_rate` gives Doppler, so a link budget needs nothing else. Do not "simplify" this into an az/el pair for symmetry with `Observation`. `off_nadir()` is the one derived accessor, and only because it is the bridge to `aoi.rs`'s `max_off_nadir` — same geocentric-nadir convention, so the two compare directly. A clock angle about nadir is deliberately absent: it is `atan2(y, x)` on public fields and it presumes nadir is the boresight.

**`EcefState::to_teme` is a complete inverse of `to_ecef`, frame-drag term included**, because the LVLH triad must be built from _inertial_ velocity — ECEF `r × v` is off by the ω⊕ term, so an orbit normal taken there is wrong. A ground point is stationary in ECEF and moving in TEME; the drag term is what gives it that velocity, and it is what makes `Pointing::range_rate` match `Observation::range_rate`.

**`LvlhState`'s velocity is the inertial relative velocity resolved on the LVLH axes**, not the derivative of the LVLH position — no `ω_LVLH × r` term is subtracted. The two differ by ~1 m/s at LEO and both look plausible, so it is documented on the type. `range_rate` is `d|p|/dt`, frame-independent, so Doppler is right either way.

Deliberately absent: a `pointing_iter`. It would be `ObservationIter` with one line changed; add it when a caller needs a swath. The CLI has no pointing command for the same reason — there is no iterator for one to drive. Python *does* have the full surface (`Predictor.point_at`, `Pointing`, `StateVectorLvlh`, `StateVectorEcef.to_teme`).

**All coordinates are in SI units (meters, m/s).** The `sgp4` crate outputs km/km·s⁻¹; conversion happens in `predict.rs` in the `From<sgp4::Prediction>` impl.

**Angles are type-safe** (`angle.rs`): `Degrees(f64)` and `Radians(f64)` tag a float with its unit so the two can't be mixed at a function boundary. There is deliberately no `From<f64>` for either — construction is always explicit. `GeodeticPoint::latitude`/`longitude` are `Degrees`; `Observation::azimuth`/`elevation` are `Radians`; `min_elevation` parameters take `impl Into<Radians>` so either unit passes directly without a round-trip. Internal-only angle math (GMST, elevation rate, sun position) stays plain `f64` — it never crosses the public API, so typing it would be ceremony without payoff.

### Orbital elements (`orbital_elements.rs`)

`TemeState::keplerian` is Vallado's `rv2coe` built from `h = r×v`, the eccentricity vector and the energy. Angles are measured in the orbit plane from the ascending node, or from TEME +X when there is none; the argument of perigee is zero when `e < 1e-9`. That one reference-axis choice covers the circular, equatorial and retrograde-equatorial cases without separate branches, so a circular orbit's `true_anomaly` is its argument of latitude. Only an unbound state (`Error::NotBound`) or a rectilinear one with no plane (`Error::NoOrbitPlane`) errors — circular and equatorial orbits are legitimate, unlike `argument_of_latitude`, which needs a node.

`µ` comes from `sgp4::WGS84` (`ke²·ae³`), not the usual 3.986004418e14, so an osculating `a` agrees with the propagator's. `MeanElements` reports the TLE's Kozai mean motion; SGP4's internal Brouwer value is not exposed by the `sgp4` crate. Osculating and mean values differ by J2 periodics (~10 km in `a`), so they are not interchangeable.

### Apsis detection (`apsides.rs`)

`ApsisIter` monitors the sign of the radial velocity `r · v` in TEME at a fixed step (60 s by default, see `ApsisIterOpts`). A sign change brackets an event: positive→negative is apogee, negative→positive is perigee. Brent's method refines the crossing time — no derivative needed, since the bracket is already known.

### Argument-of-latitude detection (`arg_lat.rs`)

`ArgLatIter` finds when the satellite reaches an argument of latitude `u₀` and yields its time directly. The event function is `sin(u − u₀)`, built from the osculating TEME state's `OrbitPlane` (`orbital_elements.rs`: `ĥ = r×v`, node `n = ẑ×ĥ`, in-plane `ĥ×n`), which `argument_of_latitude` and `keplerian` share. It is continuous, so there is no 0/360° wrap to bracket across, which `u − u₀` would have. `u` always advances in the direction of motion because it is built from `h = r×v`, so `sin(u − u₀)` rises through zero at `u₀` and falls at `u₀ + 180°` for prograde and retrograde orbits alike.

Only the rising crossings are wanted: the iterator builds its `CrossingDetector` with `ignore_falling_crossings`, which drops falling ones before refinement. There is deliberately no antipode event — `arg_lat_iter(u₀ + 180°)` is it, so a second variant would carry no information and an unfiltered default would hand callers twice the events they asked for.

`u₀ + 180°` is the opposite point of the orbit, *not* the same latitude on the other side; a request for latitude crossings is a different event function (`z/r − sin φ₀`).

An equatorial orbit has no node, so `Error::NoAscendingNode`; a non-finite argument is `Error::NonFiniteArgumentOfLatitude`, yielded once and then the iterator ends rather than failing at every sample (which `skip_errors` would turn into a silent empty iterator). Neither uses `Error::Custom`, which is reserved for user `EventFunction`s. `Radians` is returned and `impl Into<Radians>` taken, as elsewhere.

Tests validate against the TLE's mean elements (`ω + M` advancing at the mean motion) and `sin φ = sin i · sin u`, not against the algebra under test; they are good to a few tenths of a degree (mean vs osculating).

### Transit detection (`transits.rs`)

`TransitIter` steps adaptively — large steps when descending or far from `min_elevation`, smaller when approaching. Step bounds, the boundary-walk step and the max transit duration come from `TransitIterOpts`. On an Outside→Inside transition it refines the crossing time via `roots.rs`: Newton-Raphson first (elevation rate as the derivative), falling back to Brent's method (bracketed, guaranteed) if that fails.

### Horizon mask (`HorizonMask` in `transits.rs`)

**A mask is the `min_elevation` argument, not an opts field.** It says what counts as visible, which is what `min_elevation` already said; `From<Degrees>`/`From<Radians>` build a flat one with no segments, so existing call sites are unchanged and `TransitIterOpts` stays lifetime-free, `Eq` and `Hash`. `floor` is the mask's lowest point (exact, since it is linear between points), raised by `with_floor`; lookups return `max(floor, interp)`. Fields are private: `new` takes `impl IntoIterator` of owned `(Degrees, Degrees)` pairs, since every caller maps from its own point type and it collects to sort anyway — `FromIterator` is out because construction is fallible. It precomputes one `Segment { az, el, slope }` per piece (including the wrap past north), so a lookup is a `partition_point` and a multiply-add.

**`new` sorts on the wrapped azimuth, breaking ties by the listed one, largest first.** Each azimuth is a knot; two points at one azimuth are a double knot, a vertical edge, whose first point is the elevation arriving clockwise. Edges are accepted because station mask files commonly list a step that way. Where the turn closes on itself (0° and 360°, or −180° and 180°) the two points land on one knot, and only the listed value says which arrives: the larger ends the turn, so it sorts first. That is why any range convention works unchanged, including a mask of just the closing pair. A user-listed edge ties on both keys and keeps its listed order, since the sort is stable. A span over 360° is rejected because there a point and its wrapped twin each claim to arrive. `-0.0` is folded into `0.0` first, since `total_cmp` orders them.

**Masked transits are a two-stage scan.** The outer scan is the unmasked one, `ElevationAboveMin` against `floor` with `ThresholdStep`, unchanged — a flat mask never runs anything else, so masks cost nothing when unused. A mask with no point above its floor is flat too: `new` and `with_floor` drop its segments (`peak <= floor`), which matters because the CLI and Python always apply `with_floor(min_elevation)`, often above a low mask. Only for a mask with segments is each outer pass re-scanned by `ElevationAboveMask` at `FixedStep(min_step)` (walk at the same step), clamped to the pass. Since `mask ≥ floor` everywhere, every visible stretch lies inside an outer pass. A pass split by an obstruction yields two `Transit`s.

Do not fold the mask back into the `ThresholdStep` scan. `ThresholdStep` predicts `−value/rate` against a *stationary* threshold and takes `max_step` when the rate is non-positive; with a mask the threshold moves with azimuth, so a pass that culminates behind an obstruction and then descends into clear sky is stepped clean over. `test_horizon_mask_finds_every_visible_segment` is a brute-force oracle for exactly that. `ElevationAboveMask` returns no `rate` for a non-flat mask for the same reason — the elevation rate is not its derivative, and the bracketed solver needs none. Its floor-only `rate` is what keeps `detect_transit` with a plain angle on Newton refinement.

Known limit: an obstruction or gap narrower than `min_step` of track can be missed or absorbed; `min_step` is the knob.

### Illumination (`illumination.rs`)

**The shadow model is a `Predictor` setting, like `refinement`, not an opts field.** `illumination_state(t)` is one-shot and takes no opts, so a model in `IlluminationIterOpts` would leave it on the cylinder while the iterator used the cone, and the two would disagree. Opts say how to search, not what to compute.

**The iterator partitions the interval under both models.** Penumbra breaks "the negative windows are the other state" for one event function, but the umbra lies inside the penumbra cone, so two nested functions still assign every instant: an outer partition on the shadow function (`(a + b) − c`, the Sun's and Earth's discs overlapping) gives sunlit versus shadowed, and each shadowed window is re-partitioned by the umbra function (`(b − a) − c`) into penumbra and eclipse. This is the masked-transit two-stage shape. A caller wanting one state filters. Do not turn sunlit into a positive window to emit states selectively: it would hit `max_window_duration`, and orbits near dawn-dusk are sunlit for weeks. Sunlit is the gap between shadows and is never capped.

`Penumbra` was added to `IlluminationState` rather than renaming `Eclipse` to `Umbra`; `Eclipse` means "Sun fully hidden", which is the whole cylinder under the cylindrical model. The enum is deliberately not `#[non_exhaustive]`: an exhaustive match over states is the point. Antumbra needs the Sun's disc to look larger than Earth's, which no Earth orbit reaches.

The re-scan steps at `min(step, walk_step)`: a shadow lasts minutes, so the finer step is cheap. Known limits: a whole shadow shorter than `step` is missed by the outer scan, and an umbra shorter than the re-scan step between two penumbra samples is missed, which only near-grazing geometry produces. Earth is a sphere of radius `WGS84_A`; oblateness moves edges by about a second.

### Sun elevation on the ground (`GeodeticPoint::sun_elevation`)

**"Illumination", "sunlit" and "eclipse" always mean the satellite; "sun elevation" means the ground.** `IlluminationState` is the satellite against Earth's shadow, a discrete region under a `ShadowModel`. Daylight on the ground is a continuous angle compared against a caller's threshold, which has no penumbra or eclipse; do not reuse the enum for it.

`sun_elevation` lives on `GeodeticPoint` in `frames.rs`, not on `Predictor`: it needs no satellite, and for the ground beneath one it composes as `sub_point(t)?.sun_elevation(t)`. It is geometric (no refraction), and the point's altitude moves it by at most ~10″ since the Sun is 1 AU away.

Deliberately absent: an iterator over windows where the ground track is in daylight. That is mission-specific, and a caller can build it as an `EventFunction` under `generics`. If one is added, use `aoi.rs`'s `ProximityStep` with `max_sub_point_rate`: sun elevation changes no faster than the geodetic zenith turns, so the AoI no-skip guarantee carries over. Clamp to the interval rather than capping `max_window_duration`, because a dawn-dusk orbit's track stays lit or dark for weeks. Give it `rate: None`, because a fixed point's elevation rate is not the derivative once the point moves.

### `IntervalRange` and `TimeWindow` traits (`time.rs`)

Both `Range<DateTime<Utc>>` and `Transit` implement `IntervalRange`, so a `Transit` can be passed directly as an interval to `prediction_iter` or `observation_iter` to iterate over one pass.

The two traits are deliberately separate. `IntervalRange` only _reads_ an interval, which is why every iterator takes `impl IntervalRange` — a caller's own type can span time without being reconstructible. `TimeWindow: IntervalRange + Sized` adds the one method that can't be derived from reading, `with_bounds(start, end) -> Self`, and gets `clip_to` for free; it is implemented by the concrete detection results (`Transit`, `AoiWindow`, `Illumination`, `detect::Window`) only — `Range<DateTime<Utc>>` has no payload to preserve, so its `clip_to` would just duplicate `IntervalRange::intersection`. Do not merge `with_bounds` into `IntervalRange` — that would force every interval-shaped type to be constructible and break the `impl IntervalRange` parameters.

The `impl IntervalRange` parameters are by value, with a blanket `impl<T: IntervalRange + ?Sized> IntervalRange for &T` — the same shape as `Area for &A`. A caller whose interval type isn't `Copy` passes `&interval` and nothing is moved or cloned; `a..b` still passes without parentheses. Do not "fix" the move by switching the parameters to `&impl IntervalRange`: that is breaking, forces `&(a..b)` at every call site, and buys nothing the blanket impl doesn't already give. It forwards `start`/`end` only, because the three defaulted methods are pure functions of those and so already read `T`'s own bounds through the reference — a defaulted method that is _not_ derivable from them has to be forwarded, or `&T` silently takes the default. That is why `Area for &A` forwards its defaulted `max_angular_distance`: overriding it is expected there.

`with_bounds` takes `&self` and rebuilds with `..*self` rather than mutating, so payload fields (`Illumination::state`, `Window::positive`) survive clamping. New window types belong here rather than growing another inherent `clip_to`.

`clip_to` is named that way to stay clear of std's `Ord` methods. It was `clamp_to` until Rust 1.100 added an unstable `Ord::clamp_to(self, range)` (rust-lang/rust#147781), which tripped `unstable_name_collisions`; `Ord::clamp` was already avoided. A std `Ord` method wins on every implementor: it takes `self` by value and `clip_to` takes `&self`, so method resolution reaches the by-value receiver first. Keep `clamp*` names off `TimeWindow`. The window types are `DateTime` pairs and so are totally ordered; they derive `Ord` and belong in a `BTreeSet`, which is why the name has to dodge std rather than the derive being dropped.

`DateTimeIter` substitutes 1 s for a **non-positive** step only — a zero step never advances `next_time` and would yield the same instant forever, which previously hung `prediction_iter`/`observation_iter`. Any positive step is used as given, including sub-second ones: this is a _sampling_ iterator, so `Duration::milliseconds(100)` is legitimate, unlike for the coarse detection scans. Do not "make it consistent" with those — flooring here silently decimates a caller's sample rate.

## Conventions

- **Code comments**: terse, and only where the code is non-obvious. Explain _why_ the code is the way it is — never how it used to be, why it changed, what was tried instead, or anything that reads as a transcript of the discussion that produced it. Describe what is there, in the present tense, as if it had always been that way.
- **User-facing docs** (READMEs, `docs/`, docstrings) are for someone picking the library up, not a record of how it got here. Same rule: no history, no rejected alternatives, no edge cases that only came up in review. Design rationale belongs in this file instead.
- **`#![warn(missing_docs)]` is on the library**, and `make lint`'s `-D warnings` makes it fatal, so a new public item — including an error variant or a variant's field — fails CI until it is documented. Same mechanism as `clippy::must_use_candidate`; it is not something to remember.

- **The user-facing overview of the `generics` feature lives in `lib.rs`'s crate docs**, not in `detect.rs`. `detect` is a private module whose items are re-exported, so rustdoc renders nothing for its `//!` block — anything written there is invisible. `detect.rs` keeps only a short orientation note for maintainers. The equator-crossing doctest is gated with `cfg_attr(feature = "generics", doc = "```no_run")` so it compiles under `--all-features` and is skipped otherwise.

- **Every `Error` variant's payload type is exported**, `RootsError` included. A variant whose payload cannot be named forces the caller into a wildcard match.

- **Standalone docs** (`docs/`, READMEs) have exactly two jobs: get a new user to their first working prediction, and take an existing user up to the advanced `generics` surface. They are not a feature tour and not an API reference — rustdoc and `examples/` are. **Never describe an API in a doc file unless the description is testable.** A runnable snippet is fine — it breaks when it drifts. Prose is not: no function signatures, no tables of methods, no lists of a module's exports or an enum's variants. Every one of those is a second copy of something rustdoc already generates, and it silently goes stale. Link to the item instead. Same for concepts: if a docstring or an example already covers it, point at it rather than restating it.

  **Every sentence must earn its place — if it does not, cut it.** Prefer a runnable snippet to prose describing one. No design decisions or rationale in the docs at all; that goes in this file. Edge cases go in a `//` comment at the code, or in the function's docstring when a caller could actually hit one — never in a standalone page.

- **Tests**: cover every code path, not every option. One test per branch, error variant and early return; do not add a test per field, per builder knob or per combination of them. When adding a knob, exercise it only where it changes behaviour.
- `sgp4-predict/README.md` is compiled as a doctest via the `Readme` struct in `lib.rs`, so its examples cannot drift. `cargo test --all-targets` does **not** run doctests — `make test` and `test.yml` run `cargo test --doc` as a separate step for exactly this reason.

### `#[must_use]` and `#[non_exhaustive]`

**`#[must_use]` sits on the iterator and builder _structs_, not their methods.** `Iterator`'s own
`#[must_use]` propagates only through `impl Iterator` return position, so a named struct like
`PredictionIter` warns about nothing — and every `*_iter` call is lazy, making a dropped one a
silent no-op. Putting the attribute on the type covers the constructor, every `-> Self` method
(`include_end`, and every builder setter), and any future method returning it, from one
line. `DetectIter` covers the `EventIter` and `WindowIter` aliases too. Do not "complete" this by
adding method-level attributes to those types; they are already covered and would be redundant.

Method-level `#[must_use]` covers two groups. The first is methods whose _type_ should not be
must-use: `TimeWindow::clamp`, `IntervalRange::intersection` and `Tolerate::error`/`into_error`
(`Option` is not must-use), and
`TimeWindow::with_bounds`, `Predictor::with_refinement` and `Polygon::with_fill_rule` (the
receiving type is normally stored, not consumed), and
`Degrees::normalized`/`Radians::normalized` (which read like in-place mutators).

The second is every pure getter, which `clippy::must_use_candidate` flags. The lint is `warn` in
`[workspace.lints.clippy]` and `make lint`'s `-D warnings` makes it fatal, so the attribute is not
something to remember to add — a new getter fails CI without it. Trait methods and `&mut self`
methods are outside the lint's reach; leave them alone unless dropping the result is a real bug.

**`#[non_exhaustive]` is on the four public `Error` enums and deliberately _not_ on the `*Opts`
structs.** On a struct it forbids struct expressions from other crates entirely, _including_
functional-update syntax — so `AoiIterOpts { min_step: x, ..Default::default() }`, the documented
way to use them, would stop compiling downstream. Adding an `Opts` field stays a breaking change;
forcing a builder API on them is the worse trade. The cost on the error enums is that a downstream
`match` needs a `_` arm: `sgp4-predict-py/src/errors.rs` has one, mapping unknown variants to
`PyRuntimeError` since a new variant is likelier a runtime failure than bad input.

### Derives

**Every error enum is `Clone + PartialEq`, the root `Error` included.** The three foreign types it
wraps (`sgp4::Error`, `sgp4::TleError`, `sgp4::ElementsError`) all derive both, so nothing forces
the root to stop at `Debug` — a caller can `assert_eq!` on a whole `Result` without matching the
variant out first, which is what makes the sub-error derives reachable at all. `Eq` is out
everywhere: `roots::Error::FailedToConverge` carries `f64`s.

**Where a generic is only held behind a shared reference, the trait impls are hand-written**
(`AoiIter`, `GroundTrackInside`, and `ValueFn`/`RateFn` in `detect.rs`). `TransitIter`,
`ObservationIter` and `ElevationAboveMin` used to be in this list and are not any more: they own a
`GeodeticPoint` by value now, so they have no type parameter to over-bound and derive both.
`OnError`'s `Debug` is hand-written for the same reason —
`on_error`'s general case is a closure, so a derive's `F: Debug` bound would be dead exactly where
the type is most used. It is `Clone` but deliberately not `Copy`: std's iterator adapters aren't,
because a `Copy` iterator gets silently copied into a `for` loop leaving the original unadvanced. A derive bounds on the type parameter itself, so
`#[derive(Clone)]` on `AoiIter<'a, A>` emits `where A: Clone` for a field that is a
`&'a A` — making the iterator un-`Clone` for any caller-supplied `Area` that isn't. `ValueFn`
is the sharper case: `F` is always a closure and closures are never `Debug`, so a derived `Debug`
would be dead for the type's entire intended use and would propagate up through
`WindowDetector`/`DetectIter` to make the whole `generics` surface un-`Debug`. Do not "simplify"
these back to derives.

`Copy` on `GeodeticPoint`, `Observation`, `Pointing` and `Apsis` is a one-way door — removing it is
breaking, and it forecloses ever adding a non-`Copy` field. Accepted: they are small numeric records
and pass-by-value is how they read, and it is what lets every location-taking method be
`impl Into<GeodeticPoint>` without a borrow.

The window types' derived `Ord` is field-order dependent, and the chronological order is a
documented promise. `time.rs`'s `test_window_ordering_is_chronological` pins it for all four.

## Repo infrastructure

- **Git hooks**: managed by `prek` (`prek.toml`). Pre-commit runs fmt+clippy; pre-push runs test+coverage. Contributors install with `prek install`.
- **Dependencies**: `serde_yaml` (not `serde_yml`) is used for YAML parsing in dev/tests.

### Releasing

Full process in `docs/RELEASING.md`. `release-prepare.yml` (manual dispatch) bumps versions and rolls changelogs via `cargo-release` (`release.toml`), then opens a release PR; merging it triggers `release.yml`, which publishes, tags, and opens a GitHub Release per crate.

**All three crates share `major.minor`; `patch` moves independently.** A `minor`/`major` bump is workspace-wide and zeroes patch everywhere, so alignment is automatic; a `patch` bump may be scoped to one crate. Both workflows assert the invariant, as does `test.yml`.

Points that are deliberate and easy to "fix" wrongly:

- `release.toml`'s changelog pattern is anchored (`(?m)^## \[Unreleased\]$`). Unanchored, it also matches each changelog preamble's prose reference to that heading and trips `exactly = 1`.
- The second replacement block bumps the library README's `sgp4-predict = "…"` install snippet. It uses `min = 0`, not `exactly = 1`, because `pre-release-replacements` run per crate and only one of the three READMEs carries such a line.
- `release-prepare.yml` runs `cargo release version` and `cargo release replace` as separate steps rather than the all-in-one `cargo release <level>` — the all-in-one **commits**, and `create-pull-request` needs the changes left in the working tree.
- Pre-releases (`0.2.0-rc.1`) skip the changelog roll; `extract-changelog.sh` reads `[Unreleased]` for any version with a pre-release suffix, so an rc ships the pending notes and the final release rolls them.
- `release-prepare.yml` opens its PR branches under `release/…`, so `release.yml` triggers on `main` and `*.x` only. **Never add `release/**`to those triggers** — it would publish a release PR branch on push, before review. Maintenance branches are named`<major>.<minor>.x`(e.g.`1.1.x`) for the same reason.
- `cargo publish` is one invocation with multiple `-p`. Cargo stages the crates in a temp registry so the cli verifies against the to-be-published lib; this is why there is no index-propagation retry loop.
- Tag absence, not the commit, is the release signal, which is what makes a re-run resume instead of duplicating. **`0.0.0` is the "never released" sentinel** and is skipped: without it, any crate at an untagged version would publish on the next merge to `main`.

## Domain knowledge

This library operates in the LEO (Low Earth Orbit) domain. Meaningful review of functionality requires expertise in:

- **SGP4 propagation**: the underlying orbital mechanics model, its assumptions, and known limitations (e.g. accuracy degrades beyond ~7 days from TLE epoch).
- **Coordinate frames**: TEME (True Equator Mean Equinox), ECEF (Earth-Centred Earth-Fixed), ENU (East-North-Up). Mistakes in frame conversions produce silently wrong results.
- **Ground station geometry**: azimuth/elevation calculations, horizon masking, atmospheric refraction (not modelled here).
- **Apsis timing**: apogee/perigee detection via radial velocity sign change is correct for near-circular LEO orbits; behaviour near highly elliptical orbits should be verified carefully.
- **Illumination model**: `ShadowModel::Cylindrical` (the default) is a shadow cylinder of one Earth radius, which falls between the umbra and the penumbra and so puts each edge mid-penumbra. `ShadowModel::Conical` is the dual cone of a spherical Earth, adding about 10 s of penumbra per edge at LEO.
- **TLE age**: SGP4 accuracy is sensitive to TLE age. `Predictor::tle_age()` exposes this; callers should warn or reject stale TLEs (typically > 3–7 days for LEO).
