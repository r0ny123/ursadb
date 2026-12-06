//! Python bindings for `s2core` stage-2 segment queries.

use pyo3::exceptions::{PyOSError, PyValueError};
use pyo3::prelude::*;
use pyo3::types::PyAny;
use s2core::{Error, Query, Segment as CoreSegment};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

fn to_py_err(err: Error) -> PyErr {
    match err {
        Error::Io(e) => PyOSError::new_err(e.to_string()),
        other => PyValueError::new_err(other.to_string()),
    }
}

/// An open, immutable stage-2 index segment.
#[pyclass(name = "Segment", frozen)]
#[derive(Clone)]
pub struct PySegment {
    inner: Arc<CoreSegment>,
}

#[pymethods]
impl PySegment {
    #[new]
    fn new(path: PathBuf) -> PyResult<Self> {
        Self::open(path)
    }

    #[staticmethod]
    fn open(path: PathBuf) -> PyResult<Self> {
        let seg = CoreSegment::open(&path).map_err(to_py_err)?;
        Ok(Self { inner: Arc::new(seg) })
    }

    #[getter]
    fn file_count(&self) -> u32 {
        self.inner.file_count()
    }

    #[getter]
    fn capabilities(&self) -> u32 {
        self.inner.capabilities()
    }

    #[getter]
    fn byte_len(&self) -> usize {
        self.inner.byte_len()
    }

    fn verify(&self, py: Python<'_>) -> PyResult<()> {
        let seg = Arc::clone(&self.inner);
        py.detach(move || seg.verify()).map_err(to_py_err)
    }
}

enum SegmentInput {
    Open(Arc<CoreSegment>),
    Path(PathBuf),
}

/// Opens one stage-2 segment file.
#[pyfunction]
fn open(path: PathBuf) -> PyResult<PySegment> {
    PySegment::open(path)
}

/// Selects sorted candidate catalog ids for `ir`, the translator IR as JSON,
/// across `segments`. Returns `(ids, complete)`; `complete` is false when
/// `deadline_ms` ran out first, and then `ids` may be missing matches.
///
/// `segments` may contain open `Segment` objects or filesystem paths.
/// Releases the GIL while opening paths and executing the query.
#[pyfunction]
#[pyo3(signature = (segments, ir, deadline_ms=None))]
fn select(
    py: Python<'_>,
    segments: &Bound<'_, PyAny>,
    ir: &str,
    deadline_ms: Option<u64>,
) -> PyResult<(Vec<u64>, bool)> {
    let query = Query::from_json(ir).map_err(to_py_err)?;
    let mut inputs = Vec::new();
    for item in segments.try_iter()? {
        let item = item?;
        if let Ok(seg) = item.extract::<PyRef<'_, PySegment>>() {
            inputs.push(SegmentInput::Open(Arc::clone(&seg.inner)));
        } else {
            inputs.push(SegmentInput::Path(item.extract::<PathBuf>()?));
        }
    }
    let deadline = deadline_ms.map(|ms| Instant::now() + Duration::from_millis(ms));
    let result = py
        .detach(move || -> s2core::Result<s2core::SelectResult> {
            let mut opened = Vec::new();
            for input in &inputs {
                if let SegmentInput::Path(path) = input {
                    opened.push(CoreSegment::open(path)?);
                }
            }
            let mut refs = Vec::with_capacity(inputs.len());
            let mut open_idx = 0;
            for input in &inputs {
                match input {
                    SegmentInput::Open(seg) => refs.push(seg.as_ref()),
                    SegmentInput::Path(_) => {
                        refs.push(&opened[open_idx]);
                        open_idx += 1;
                    }
                }
            }
            s2core::select(&refs, &query, deadline)
        })
        .map_err(to_py_err)?;
    Ok((result.ids, result.complete))
}

#[pymodule]
fn s2py(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_class::<PySegment>()?;
    m.add_function(wrap_pyfunction!(open, m)?)?;
    m.add_function(wrap_pyfunction!(select, m)?)?;
    Ok(())
}
