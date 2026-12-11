# Python bindings (`sgp4-predict-py/`)

## Commands

Run from within `sgp4-predict-py/`:

```bash
make dev         # compile the Rust extension in-place (maturin develop)
make test        # compile + run pytest
make lint        # ruff check --fix + ruff format (fixes in place, like the Rust make lint)
make lint-check  # what CI runs: ruff check + ruff format --check, no fixing
```

**`dev` is an optional-dependency _extra_, not a dependency group, so plain `uv sync` omits `ruff`, `pytest` and `maturin` — and uninstalls them if a previous run put them there.** Every target therefore depends on `init`, which passes `--extra dev`. Do not "simplify" that back to a bare `uv sync`: the failure mode is silent, because a stale `ruff` left on `PATH` keeps answering and `make lint` passes locally against a version CI does not use. That is exactly how an unsorted `__all__` reached CI once — the venv held ruff 0.15.21 while `pyproject.toml` pins 0.16.2, and RUF022 only fires on the latter.

**`extend-exclude` names `**/_sgp4_predict/*.pyi`, not `**/*.pyi`.** Only the _generated_ stub is excluded, because `stub-gen` owns its formatting and `python.yml` fails on any diff — ruff reformatting it would deadlock the two. The hand-maintained `sgp4_predict/__init__.pyi` **is** linted: under the old blanket glob it was invisible to both `check` and `format`, so an out-of-band `ruff check --fix` on it by explicit path (which bypasses the exclude) once stripped its `# ruff: noqa` header and re-sorted `__all__` with no lint failure either before or after. Widening the glob back would restore that blind spot. Ruff's `.pyi` semantics mean the re-export star import needs no `noqa` of its own.

`make lint` fixes in place, so it can pass on a dirty tree that CI then rejects. `make lint-check` mirrors CI; run it before pushing.

To regenerate stubs after Rust API changes, run from the **repo root**:

```bash
PYO3_PYTHON=$PWD/sgp4-predict-py/.venv/bin/python \
  cargo run --manifest-path sgp4-predict-py/Cargo.toml --bin stub-gen
```

`make stubs` inside `sgp4-predict-py/` fails when `VIRTUAL_ENV` points elsewhere — use the explicit command above instead.

## Type stubs

`python/sgp4_predict/_sgp4_predict/__init__.pyi` is **generated but committed**, because the release workflow only runs `maturin build` on a clean checkout — an ignored stub would simply be absent from every published wheel, leaving everything it declares untyped. `python.yml` regenerates it and fails on a diff, so it cannot drift. `py.typed` sits beside it; without that marker PEP 561 tells type checkers to ignore the stubs entirely.

A `&Bound<'_, PyAny>` parameter would otherwise land in the stub as `typing.Any`, so the Python type it really accepts has to be stated somewhere. Two ways, and the choice is about repetition:

- **A newtype in `convert.rs`** pairing `FromPyObject` with `PyStubType` — `LatLonArg`, `IntervalArg`. This is the form to reach for: the conversion and the annotation are declared together once, and every signature then just names the type. It also moves the extraction to the boundary, so method bodies take the converted value instead of threading an `extract_*(…)?` call through each one.
- **`#[gen_stub(override_type(type_repr = …, imports = …))]`** on the argument, for the handful a newtype cannot express: `sgp4_predict.Area` (`detect_aoi` wants the borrowed `AreaRef<'a>`, whose lifetime comes from the `&Bound` rather than `'py`, which `FromPyObject` cannot return), the polygon `vertices` iterable, and `Elements.from_dict`.

Both produce the same stub, so switching one to the other is verifiable: regenerate and diff.

The resulting import cycle between the two stub files is fine; type checkers resolve stub imports lazily.

`__next__` returns `PyResult<Option<T>>`, but pyo3 turns `Ok(None)` into `StopIteration` rather than yielding it, so each one carries `#[gen_stub(override_return_type(…))]` naming `T`. Without it every `for x in iter:` binds `T | None` and reads as a type error downstream.

Consequently the hand-maintained `sgp4_predict/__init__.pyi` holds **only** what cannot be generated: the `IntervalRange` protocol and the `LatLonLike`/`Area` aliases. Do not redeclare a generated class there — a redeclaration _replaces_ it, silently dropping every docstring the Rust source supplies. This is also why the window helpers live in Rust rather than a Python mixin: pyo3 builds heap types, so a mixin's members _can_ be grafted on at import time, but no type checker would see them.

## Window types (`types/window.rs`)

`Interval`, `Transit`, `AoiWindow` and `Illumination` share one `#[pymethods]` block emitted by `window_pymethods!`. pyo3 permits a single such impl per class, hence the trailing token stream for per-type members rather than a second block; the `start`/`end`/`duration_seconds` docstrings are parameters because each type words them differently.

`duration_seconds` is deprecated in favour of `duration`, so the macro emits it from a second arm and `Interval` — which never had it — simply omits the parameter. The `__repr__`s call the free `duration_seconds` function rather than the getter, which would raise the warning.

`clip_to` is deliberately absent: Rust's returns `Self` with the payload preserved, and none of the three detection windows has a Python constructor, so the binding could only hand back an `Interval` — a different contract under the same name.

## Tuning knobs

Every method with a `*_with_opts` sibling in the library takes that struct's fields as keyword-only arguments, each `Option` defaulting to `None`. The builders in `predictor.rs` resolve `None` against the library's own `Default`, so a value is never written twice and the bindings cannot drift from the library; the unit tests there pin that and the per-kwarg wiring.

A default's value is not visible from Python. Anything the bindings could show is the _requested_ value, not the one the run uses — the library clamps afterwards (`aoi.rs`'s `step_bounds`, `MIN_POSITIVE_STEP` elsewhere) — so showing it would need the library to resolve its `*Opts` and hand the resolved struct back.

The `Refinement` used by the iterators comes from `Predictor.with_refinement`, not a per-call kwarg.

## Conventions

Angles are plain `float` with `_deg`-suffixed field/arg names, converted to/from the library's `Degrees`/`Radians` at the FFI boundary — the Rust type safety deliberately stops here.

`Pointing` stores `direction` as a plain `[f64; 3]` and exposes it as a `Vec3` getter, matching how `Observation` stores radians and exposes `*_deg` — the library's `UnitVector<Lvlh>` type safety stops at the boundary like every other typed value.

`GeodeticPoint` is the one location type on both sides. Anywhere the Rust API takes `impl Into<GeodeticPoint>`, the Python method takes a `GeodeticPoint` and passes its `inner` through.

## Areas of interest (`area.rs`)

`area.rs` wraps all three shapes and dispatches through a private `AreaKind` enum implementing `Area`. That exists because `AoiIter<'a, A: Area>` is generic and `A` is implicitly `Sized`, so `Box<dyn Area>` does not fit without relaxing the library's bound; the enum keeps the change on the Python side. `AoiIter` then borrows an owned `AreaKind` through `ouroboros`, and is the only wrapper that needs to — every other library iterator owns its inputs, so the Python wrapper holds one directly.

`AreaRef<'a>` is the borrowed twin of `AreaKind`, for `detect_aoi`, which does not outlive its argument. All three pyclasses are `frozen`, so `Bound::cast::<Polygon>()?.get()` yields a reference and the vertex vector is never cloned; `extract_area` clones out of an `AreaRef` rather than duplicating the dispatch. Note pyo3 spells this `cast`, not `downcast`. `LatLonArg`'s `FromPyObject` uses `cast` for that reason plus one more: the tuple form is the documented common case, and only `cast` misses without constructing a Python exception.

Constructors take `LatLonArg`, so a point may be a `LatLon`, a `GeodeticPoint`, or a `(latitude_deg, longitude_deg)` tuple. The polygon `vertices` argument stays a `&Bound<'_, PyAny>` with an `override_type`: it is iterated rather than extracted, so a `Vec<LatLonArg>` would narrow the stub to a sequence and reject a generator.

The cap `max_window_duration` sets is only escapable for an area the track actually leaves — a whole-Earth box has no window end, so it raises whatever the cap is.

Test-sizing gotcha: a _symmetric_ latitude band cannot trip the one-hour default for a LEO satellite, because its two in-band arcs are each at most half an orbit and only exceed an hour by merging (i.e. permanently inside). `tests/test_aoi.py` uses `latitude_band(-90, 60)`, whose windows are ~85 min.
