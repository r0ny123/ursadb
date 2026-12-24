//! Python bindings for `ursadb-core` segment queries.

use pyo3::exceptions::{PyOSError, PyValueError};
use pyo3::prelude::*;
use pyo3::types::{PyAny, PyBytes};
use pyo3::IntoPyObjectExt;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};
use ursadb_core::{Error, Query, Segment as CoreSegment};

fn to_py_err(err: Error) -> PyErr {
    match err {
        Error::Io(e) => PyOSError::new_err(e.to_string()),
        other => PyValueError::new_err(other.to_string()),
    }
}

/// An open, immutable index segment.
#[pyclass(name = "Segment", frozen)]
#[derive(Clone)]
pub struct PySegment {
    inner: Arc<CoreSegment>,
}

#[pymethods]
impl PySegment {
    #[new]
    #[pyo3(signature = (path, fast_dir=None))]
    fn new(path: PathBuf, fast_dir: Option<PathBuf>) -> PyResult<Self> {
        Self::open(path, fast_dir)
    }

    /// Reads all but the segment's rows and tiles from its fast copy in
    /// `fast_dir`, if it has a matching one there.
    #[staticmethod]
    #[pyo3(signature = (path, fast_dir=None))]
    fn open(path: PathBuf, fast_dir: Option<PathBuf>) -> PyResult<Self> {
        let seg = match fast_dir {
            Some(dir) => CoreSegment::open_with_fast_copy(&path, &dir),
            None => CoreSegment::open(&path),
        };
        Ok(Self { inner: Arc::new(seg.map_err(to_py_err)?) })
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

    /// SHA-256 that stands for the whole content of the segment.
    #[getter]
    fn digest<'py>(&self, py: Python<'py>) -> Bound<'py, PyBytes> {
        PyBytes::new(py, &self.inner.digest())
    }

    /// The window and the shortest, average and longest chunk of a chunked
    /// segment, in bytes; None for any other.
    #[getter]
    fn chunking(&self) -> Option<(u32, u32, u32, u32)> {
        let chunking = self.inner.units()?.chunking;
        Some((chunking.window, chunking.min, chunking.avg, chunking.max))
    }

    fn verify(&self, py: Python<'_>) -> PyResult<()> {
        let seg = Arc::clone(&self.inner);
        py.detach(move || seg.verify()).map_err(to_py_err)
    }

    /// Checks the CRC32C of every page (media integrity: bit rot, truncation).
    ///
    /// It does not check that what the pages say makes sense, so it is not a
    /// substitute for a full ``verify()``.
    fn verify_checksums(&self, py: Python<'_>) -> PyResult<()> {
        let seg = Arc::clone(&self.inner);
        py.detach(move || seg.verify_checksums()).map_err(to_py_err)
    }
}

enum SegmentInput {
    Open(Arc<CoreSegment>),
    Path(PathBuf),
}

/// Opens one segment file, with its fast copy in `fast_dir` if given.
#[pyfunction]
#[pyo3(signature = (path, fast_dir=None))]
fn open(path: PathBuf, fast_dir: Option<PathBuf>) -> PyResult<PySegment> {
    PySegment::open(path, fast_dir)
}

/// Selects sorted candidate catalog ids for `ir`, the translator IR as JSON,
/// across `segments`. Returns `(ids, complete)`; `complete` is false when
/// `deadline_ms` ran out first, and then `ids` may be missing matches.
/// With `with_bytes`, returns `(ids, complete, bytes_touched)`, where
/// `bytes_touched` is the bytes of the distinct segment file pages the query
/// read: what it costs from disk with a cold page cache.
///
/// `segments` may contain open `Segment` objects or filesystem paths.
/// Releases the GIL while opening paths and executing the query.
#[pyfunction]
#[pyo3(signature = (segments, ir, deadline_ms=None, *, with_bytes=false))]
fn select<'py>(
    py: Python<'py>,
    segments: &Bound<'py, PyAny>,
    ir: &str,
    deadline_ms: Option<u64>,
    with_bytes: bool,
) -> PyResult<Bound<'py, PyAny>> {
    let result = with_segments(py, segments, ir, deadline_ms, ursadb_core::select)?;
    select_output(py, result.ids, result.complete, result.bytes_touched, with_bytes)
}

/// Like `select`, with the sorted, distinct ids packed as little-endian u64s.
#[pyfunction]
#[pyo3(signature = (segments, ir, deadline_ms=None, *, with_bytes=false))]
fn select_ids<'py>(
    py: Python<'py>,
    segments: &Bound<'py, PyAny>,
    ir: &str,
    deadline_ms: Option<u64>,
    with_bytes: bool,
) -> PyResult<Bound<'py, PyAny>> {
    let result = with_segments(py, segments, ir, deadline_ms, ursadb_core::select)?;
    let ids = PyBytes::new_with(py, result.ids.len() * size_of::<u64>(), |bytes| {
        for (dest, id) in bytes.chunks_exact_mut(size_of::<u64>()).zip(result.ids) {
            dest.copy_from_slice(&id.to_le_bytes());
        }
        Ok(())
    })?;
    select_output(py, ids, result.complete, result.bytes_touched, with_bytes)
}

fn select_output<'py>(
    py: Python<'py>,
    ids: impl IntoPyObject<'py>,
    complete: bool,
    bytes_touched: u64,
    with_bytes: bool,
) -> PyResult<Bound<'py, PyAny>> {
    if with_bytes {
        (ids, complete, bytes_touched).into_bound_py_any(py)
    } else {
        (ids, complete).into_bound_py_any(py)
    }
}

/// Returns `(count, complete)` without reading catalog ids. Each catalog id
/// must occur only once across the supplied segments.
#[pyfunction]
#[pyo3(signature = (segments, ir, deadline_ms=None))]
fn select_count(
    py: Python<'_>,
    segments: &Bound<'_, PyAny>,
    ir: &str,
    deadline_ms: Option<u64>,
) -> PyResult<(u64, bool)> {
    with_segments(py, segments, ir, deadline_ms, ursadb_core::select_count)
}

fn with_segments<T: Send>(
    py: Python<'_>,
    segments: &Bound<'_, PyAny>,
    ir: &str,
    deadline_ms: Option<u64>,
    run: impl FnOnce(&[&CoreSegment], &Query, Option<Instant>) -> ursadb_core::Result<T> + Send,
) -> PyResult<T> {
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
    py.detach(move || {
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
        run(&refs, &query, deadline)
    })
    .map_err(to_py_err)
}

#[pymodule]
fn ursadb(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_class::<PySegment>()?;
    m.add_function(wrap_pyfunction!(open, m)?)?;
    m.add_function(wrap_pyfunction!(select, m)?)?;
    m.add_function(wrap_pyfunction!(select_ids, m)?)?;
    m.add_function(wrap_pyfunction!(select_count, m)?)?;
    Ok(())
}
