//! Python bindings for Gulfo: the native module `gulfo._gulfo`.
//!
//! This layer is deliberately thin: it moves arrays, tables and definitions across the
//! boundary and releases the GIL around file work. The Python package `gulfo` builds the
//! user-facing API on it (selections, polars catalogs, grid helpers).
//!
//! Conventions:
//! - Arrays cross as NumPy arrays in C order, with the array's own dtype.
//! - Table columns cross as dicts: `name`, `type` (a Gulfo table type, SPEC §2.5), `len`,
//!   optional `tz` and `valid` (a bool array, present only when the column has nulls), and
//!   the values: `values` (an array of the physical type) for primitives, dates, timestamps
//!   and durations; `lens` (int32) and `data` (bytes) for strings and binary; `lens` and
//!   `child` (a dict without name or validity) for lists; nothing more for null columns.
//! - Definitions that are JSON in the file (attributes, array metadata, grid information)
//!   cross as JSON text.

// glibc returns freed chunk-sized buffers to the OS, so every write and read faulted them
// back in; mimalloc keeps them for reuse.
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};

use gulfo::codecs::{Selection, pipelines_from_json};
use gulfo::data::{DType, Data, DataMut, DataRef, NdArray, NdRef, Scalar};
use gulfo::overview::Method;
use gulfo::table::{ColType, Column, Table, Values};
use gulfo::{
    ArraySpec, Collection, CreateOptions, Decimals, File, Grid, GridSource, GridTarget, Grids, Merge, NewCells, NewGrid, NewIrregular,
    NewLevel, RegularGrid,
};
use numpy::{Element, PyArray1, PyArrayMethods, PyReadonlyArray1, PyReadonlyArrayDyn, PyReadwriteArrayDyn, PyUntypedArrayMethods};
use pyo3::create_exception;
use pyo3::exceptions::{
    PyBaseException, PyException, PyKeyError, PyLookupError, PyRuntimeError, PyTimeoutError, PyTypeError, PyValueError,
};
use pyo3::prelude::*;
use pyo3::types::{PyBytes, PyDict, PyList};
use serde_json::{Value, json};

create_exception!(_gulfo, FormatError, PyException, "The file breaks the Gulfo format.");
create_exception!(_gulfo, GridNotFound, PyLookupError, "No grid source has the grid a file references.");
create_exception!(_gulfo, CollectionError, FormatError, "A collection member disagrees with the collection or its index.");
create_exception!(_gulfo, AnalysisError, PyValueError, "An analysis is invalid, or can't be evaluated.");

/// A Gulfo error as the matching Python exception.
fn err(e: gulfo::Error) -> PyErr {
    match e {
        gulfo::Error::Format(m) => FormatError::new_err(m),
        gulfo::Error::GridNotFound(m) => GridNotFound::new_err(m),
        gulfo::Error::Collection(m) => CollectionError::new_err(m),
        gulfo::Error::Value(m) => PyValueError::new_err(m),
        gulfo::Error::Analysis(m) => AnalysisError::new_err(m),
        gulfo::Error::Timeout(m) => PyTimeoutError::new_err(m),
        // a Python file object's read failed: re-raise its exception
        gulfo::Error::Io(e) if e.get_ref().is_some_and(|x| x.is::<PyErr>()) => *e.into_inner().unwrap().downcast::<PyErr>().unwrap(),
        gulfo::Error::Io(e) => e.into(), // FileNotFoundError and the like
        gulfo::Error::Json(e) => PyValueError::new_err(e.to_string()),
        // raised by a Python grid lookup: re-raise it as it was
        gulfo::Error::External(e) => match e.downcast::<PyErr>() {
            Ok(e) => *e,
            Err(e) => PyRuntimeError::new_err(e.to_string()),
        },
    }
}

trait OrPy<T> {
    fn py(self) -> PyResult<T>;
}

impl<T> OrPy<T> for gulfo::Result<T> {
    fn py(self) -> PyResult<T> {
        self.map_err(err)
    }
}

fn value_error(m: impl Into<String>) -> PyErr {
    PyValueError::new_err(m.into())
}

fn parse_json(s: &str, what: &str) -> PyResult<Value> {
    serde_json::from_str(s).map_err(|e| value_error(format!("{what}: {e}")))
}

// --- arrays ---------------------------------------------------------------------------------

fn to_numpy<'py, T: Element>(py: Python<'py>, v: Vec<T>, shape: &[usize]) -> PyResult<Bound<'py, PyAny>> {
    Ok(PyArray1::from_vec(py, v).reshape(shape.to_vec())?.into_any())
}

/// A typed buffer as a NumPy array of `shape`.
fn data_to_numpy<'py>(py: Python<'py>, d: Data, shape: &[usize]) -> PyResult<Bound<'py, PyAny>> {
    match d {
        Data::Bool(v) => to_numpy(py, v.into_iter().map(|b| b != 0).collect::<Vec<bool>>(), shape),
        Data::Int8(v) => to_numpy(py, v, shape),
        Data::Int16(v) => to_numpy(py, v, shape),
        Data::Int32(v) => to_numpy(py, v, shape),
        Data::Int64(v) => to_numpy(py, v, shape),
        Data::UInt8(v) => to_numpy(py, v, shape),
        Data::UInt16(v) => to_numpy(py, v, shape),
        Data::UInt32(v) => to_numpy(py, v, shape),
        Data::UInt64(v) => to_numpy(py, v, shape),
        Data::Float32(v) => to_numpy(py, v, shape),
        Data::Float64(v) => to_numpy(py, v, shape),
    }
}

fn nd_to_numpy<'py>(py: Python<'py>, a: NdArray) -> PyResult<Bound<'py, PyAny>> {
    data_to_numpy(py, a.data, &a.shape)
}

fn extract<T: Element + Copy>(obj: &Bound<'_, PyAny>, dtype: DType) -> PyResult<(Vec<T>, Vec<usize>)> {
    let a: PyReadonlyArrayDyn<T> = obj.extract().map_err(|_| value_error(format!("expected a NumPy array of {}", dtype.name())))?;
    let shape = a.shape().to_vec();
    let v = match a.as_slice().ok().filter(|_| a.is_c_contiguous()) {
        Some(s) => s.to_vec(),
        None => a.as_array().iter().copied().collect(),
    };
    Ok((v, shape))
}

/// A NumPy array of element type `dtype` as a typed buffer and its shape.
fn numpy_to_data(obj: &Bound<'_, PyAny>, dtype: DType) -> PyResult<(Data, Vec<usize>)> {
    Ok(match dtype {
        DType::Bool => {
            let (v, s) = extract::<bool>(obj, dtype)?;
            (Data::Bool(v.into_iter().map(u8::from).collect()), s)
        }
        DType::Int8 => extract(obj, dtype).map(|(v, s)| (Data::Int8(v), s))?,
        DType::Int16 => extract(obj, dtype).map(|(v, s)| (Data::Int16(v), s))?,
        DType::Int32 => extract(obj, dtype).map(|(v, s)| (Data::Int32(v), s))?,
        DType::Int64 => extract(obj, dtype).map(|(v, s)| (Data::Int64(v), s))?,
        DType::UInt8 => extract(obj, dtype).map(|(v, s)| (Data::UInt8(v), s))?,
        DType::UInt16 => extract(obj, dtype).map(|(v, s)| (Data::UInt16(v), s))?,
        DType::UInt32 => extract(obj, dtype).map(|(v, s)| (Data::UInt32(v), s))?,
        DType::UInt64 => extract(obj, dtype).map(|(v, s)| (Data::UInt64(v), s))?,
        DType::Float32 => extract(obj, dtype).map(|(v, s)| (Data::Float32(v), s))?,
        DType::Float64 => extract(obj, dtype).map(|(v, s)| (Data::Float64(v), s))?,
    })
}

/// Run `f` on a view of a NumPy array of element type `T`: its own memory when it is
/// C-contiguous, else a copy.
fn view_typed<T: Element + Copy, R>(
    obj: &Bound<'_, PyAny>,
    dtype: DType,
    wrap: for<'a> fn(&'a [T]) -> DataRef<'a>,
    f: impl FnOnce(NdRef<'_>) -> PyResult<R>,
) -> PyResult<R> {
    let a: PyReadonlyArrayDyn<T> = obj.extract().map_err(|_| value_error(format!("expected a NumPy array of {}", dtype.name())))?;
    let shape = a.shape().to_vec();
    let owned: Vec<T>;
    let v = match a.as_slice().ok().filter(|_| a.is_c_contiguous()) {
        Some(v) => v,
        None => {
            owned = a.as_array().iter().copied().collect();
            &owned
        }
    };
    f(NdRef::new(&shape, wrap(v)).py()?)
}

/// Run `f` on a view of a NumPy array of element type `dtype`, without copying it when it
/// is C-contiguous (bools are copied). The array must not change until `f` returns, which
/// may run without the GIL.
fn with_numpy<R>(obj: &Bound<'_, PyAny>, dtype: DType, f: impl FnOnce(NdRef<'_>) -> PyResult<R>) -> PyResult<R> {
    match dtype {
        DType::Bool => {
            let (v, shape) = extract::<bool>(obj, dtype)?;
            let v: Vec<u8> = v.into_iter().map(u8::from).collect();
            f(NdRef::new(&shape, DataRef::Bool(&v)).py()?)
        }
        DType::Int8 => view_typed(obj, dtype, |v| DataRef::Int8(v), f),
        DType::Int16 => view_typed(obj, dtype, |v| DataRef::Int16(v), f),
        DType::Int32 => view_typed(obj, dtype, |v| DataRef::Int32(v), f),
        DType::Int64 => view_typed(obj, dtype, |v| DataRef::Int64(v), f),
        DType::UInt8 => view_typed(obj, dtype, |v| DataRef::UInt8(v), f),
        DType::UInt16 => view_typed(obj, dtype, |v| DataRef::UInt16(v), f),
        DType::UInt32 => view_typed(obj, dtype, |v| DataRef::UInt32(v), f),
        DType::UInt64 => view_typed(obj, dtype, |v| DataRef::UInt64(v), f),
        DType::Float32 => view_typed(obj, dtype, |v| DataRef::Float32(v), f),
        DType::Float64 => view_typed(obj, dtype, |v| DataRef::Float64(v), f),
    }
}

fn nd_from_numpy(obj: &Bound<'_, PyAny>, dtype: DType) -> PyResult<NdArray> {
    let (d, shape) = numpy_to_data(obj, dtype)?;
    NdArray::new(shape, d).py()
}

/// Position lists (one int64 array per dimension) as indexes.
fn positions(idx: Vec<PyReadonlyArray1<'_, i64>>) -> PyResult<Vec<Vec<usize>>> {
    idx.iter()
        .map(|a| a.as_array().iter().map(|&p| usize::try_from(p).map_err(|_| value_error(format!("negative position {p}")))).collect())
        .collect()
}

// --- tables ---------------------------------------------------------------------------------

/// The values of a column (or a list's child) into `d`.
fn values_to_py(py: Python<'_>, ty: &ColType, v: &Values, d: &Bound<'_, PyDict>) -> PyResult<()> {
    d.set_item("type", ty.name())?;
    d.set_item("len", v.len())?;
    match v {
        Values::Prim(data) => d.set_item("values", data_to_numpy(py, data.clone(), &[data.len()])?)?,
        Values::Bytes { lens, data } => {
            d.set_item("lens", PyArray1::from_slice(py, lens))?;
            d.set_item("data", PyBytes::new(py, data))?;
        }
        Values::List { lens, child } => {
            let ColType::List(inner) = ty else { return Err(value_error("list values without a list type")) };
            d.set_item("lens", PyArray1::from_slice(py, lens))?;
            let c = PyDict::new(py);
            values_to_py(py, inner, child, &c)?;
            d.set_item("child", c)?;
        }
        Values::Null(_) => {}
    }
    Ok(())
}

fn column_to_py<'py>(py: Python<'py>, c: &Column) -> PyResult<Bound<'py, PyDict>> {
    let d = PyDict::new(py);
    d.set_item("name", &c.name)?;
    values_to_py(py, &c.ty, &c.values, &d)?;
    if let Some(tz) = &c.tz {
        d.set_item("tz", tz)?;
    }
    if let Some(v) = &c.validity
        && c.ty != ColType::Null
    {
        d.set_item("valid", PyArray1::from_slice(py, v))?;
    }
    Ok(d)
}

fn table_to_py<'py>(py: Python<'py>, t: &Table) -> PyResult<Bound<'py, PyList>> {
    PyList::new(py, t.columns.iter().map(|c| column_to_py(py, c)).collect::<PyResult<Vec<_>>>()?)
}

fn item<'py>(d: &Bound<'py, PyDict>, key: &str) -> PyResult<Bound<'py, PyAny>> {
    d.get_item(key)?.ok_or_else(|| PyKeyError::new_err(format!("column dict has no {key:?}")))
}

fn i32s(obj: &Bound<'_, PyAny>) -> PyResult<Vec<i32>> {
    let a: PyReadonlyArray1<i32> = obj.extract().map_err(|_| value_error("lens must be an int32 array"))?;
    Ok(a.as_array().to_vec())
}

fn values_from_py(ty: &ColType, d: &Bound<'_, PyDict>) -> PyResult<Values> {
    Ok(match ty {
        ColType::Null => Values::Null(item(d, "len")?.extract()?),
        ColType::String | ColType::Binary => Values::Bytes { lens: i32s(&item(d, "lens")?)?, data: item(d, "data")?.extract::<Vec<u8>>()? },
        ColType::List(inner) => {
            let child = item(d, "child")?;
            let child = child.cast::<PyDict>()?;
            Values::List { lens: i32s(&item(d, "lens")?)?, child: Box::new(values_from_py(inner, child)?) }
        }
        ColType::Prim(dt) => Values::Prim(numpy_to_data(&item(d, "values")?, *dt)?.0),
        ColType::Date32 => Values::Prim(numpy_to_data(&item(d, "values")?, DType::Int32)?.0),
        ColType::Timestamp(_) | ColType::Duration(_) => Values::Prim(numpy_to_data(&item(d, "values")?, DType::Int64)?.0),
    })
}

fn column_from_py(d: &Bound<'_, PyAny>) -> PyResult<Column> {
    let d = d.cast::<PyDict>()?;
    let name: String = item(d, "name")?.extract()?;
    let ty = ColType::parse(&item(d, "type")?.extract::<String>()?).py()?;
    let mut c = Column::new(name, ty.clone(), values_from_py(&ty, d)?);
    c.tz = d.get_item("tz")?.map(|x| x.extract()).transpose()?;
    if let Some(v) = d.get_item("valid")? {
        let a: PyReadonlyArray1<bool> = v.extract().map_err(|_| value_error("valid must be a bool array"))?;
        let v = a.as_array().to_vec();
        if v.len() != c.len() {
            return Err(value_error(format!("column {:?}: {} validity flags for {} rows", c.name, v.len(), c.len())));
        }
        if v.iter().any(|b| !b) {
            c.validity = Some(v);
        }
    }
    Ok(c)
}

fn table_from_py(columns: &Bound<'_, PyList>, rows: usize) -> PyResult<Table> {
    let columns: Vec<Column> = columns.iter().map(|c| column_from_py(&c)).collect::<PyResult<_>>()?;
    if let Some(c) = columns.iter().find(|c| c.len() != rows) {
        return Err(value_error(format!("column {:?} has {} rows, not {rows}", c.name, c.len())));
    }
    Ok(Table { rows, columns })
}

// --- grids ----------------------------------------------------------------------------------

/// The grid of an open file or collection, or a grid already resolved; None for anything
/// else.
fn grid_of(o: &Bound<'_, PyAny>) -> PyResult<Option<Arc<Grid>>> {
    if let Ok(f) = o.cast::<PyFile>() {
        return Ok(Some(f.borrow().lock()?.as_ref().unwrap().grid.clone()));
    }
    if let Ok(c) = o.cast::<PyCollection>() {
        return Ok(Some(c.borrow().inner.grid.clone()));
    }
    if let Ok(g) = o.cast::<PyGrid>() {
        return Ok(Some(g.borrow().inner.clone()));
    }
    Ok(None)
}

/// Where a mapping or lookup says a grid is: an open grid, or the path of a file embedding it.
fn grid_target(o: &Bound<'_, PyAny>) -> PyResult<GridTarget> {
    Ok(match grid_of(o)? {
        Some(g) => GridTarget::Grid(g),
        None => GridTarget::Path(o.extract()?),
    })
}

/// A grid source: an open grid, a mapping from fingerprint to target, a callable taking a
/// fingerprint and returning a target or None, or a path (a grid file, a directory of them
/// or a library).
fn grid_source(o: &Bound<'_, PyAny>) -> PyResult<GridSource> {
    if let Some(g) = grid_of(o)? {
        return Ok(GridSource::Grid(g));
    }
    if let Ok(m) = o.cast::<PyDict>() {
        let map = m.iter().map(|(k, v)| Ok((k.extract::<String>()?, grid_target(&v)?))).collect::<PyResult<_>>()?;
        return Ok(GridSource::Map(map));
    }
    if o.is_callable() {
        let f: Py<PyAny> = o.clone().unbind();
        let ext = |e: PyErr| gulfo::Error::External(Box::new(e));
        return Ok(GridSource::Lookup(Arc::new(move |fp: &str| {
            Python::attach(|py| {
                let t = f.bind(py).call1((fp,)).map_err(ext)?;
                if t.is_none() { Ok(None) } else { grid_target(&t).map(Some).map_err(ext) }
            })
        })));
    }
    Ok(GridSource::path(o.extract::<PathBuf>()?))
}

/// The resolver for an optional `Grids` argument: the one given (shared, with what it has
/// found so far) or an empty one.
fn resolver(grids: Option<PyRef<'_, PyGrids>>) -> Arc<Grids> {
    grids.map(|g| g.inner.clone()).unwrap_or_default()
}

/// Grid sources, tried in turn, that remember the grids they find: share one between opens
/// to scan directories, read libraries and read each grid only once.
#[pyclass(module = "gulfo._gulfo", name = "Grids", frozen)]
struct PyGrids {
    inner: Arc<Grids>,
}

/// An axis as passed from Python: (name, values, sorted, (lower, upper) bounds, attrs JSON).
type PyAxis<'py> = (String, Bound<'py, PyAny>, Option<bool>, Option<(Bound<'py, PyAny>, Bound<'py, PyAny>)>, Option<String>);

#[pymethods]
impl PyGrids {
    #[new]
    #[pyo3(signature = (sources, reader_options=None))]
    fn new(sources: &Bound<'_, PyList>, reader_options: Option<&Bound<'_, PyDict>>) -> PyResult<PyGrids> {
        let sources = sources.iter().map(|s| grid_source(&s)).collect::<PyResult<_>>()?;
        let http = reader_options.map(http_options).transpose()?.unwrap_or_default();
        Ok(PyGrids { inner: Arc::new(Grids::new(sources).with_http(http)) })
    }

    /// The grid with `fingerprint`.
    fn resolve(&self, py: Python<'_>, fingerprint: &str) -> PyResult<PyGrid> {
        let g = self.inner.clone();
        Ok(PyGrid { inner: py.detach(|| g.resolve(fingerprint)).py()? })
    }

    /// Remember the grid of an open file or collection (the full grid, for a cell subset).
    fn add(&self, grid: &Bound<'_, PyAny>) -> PyResult<()> {
        let g = grid_of(grid)?.ok_or_else(|| value_error("add takes an open File, Collection or Grid"))?;
        self.inner.add(&g);
        Ok(())
    }

    /// Fingerprints of the grids found or added so far.
    fn cached(&self) -> Vec<String> {
        self.inner.cached()
    }
}

/// A grid resolved by fingerprint, not tied to an open file.
#[pyclass(module = "gulfo._gulfo", name = "Grid", frozen)]
struct PyGrid {
    inner: Arc<Grid>,
}

#[pymethods]
impl PyGrid {
    fn grid_info(&self) -> String {
        grid_info(&self.inner).to_string()
    }

    fn grid_mask<'py>(&self, py: Python<'py>, level: usize) -> PyResult<Option<Bound<'py, PyAny>>> {
        grid_mask(py, &self.inner, level)
    }

    #[pyo3(signature = (level, columns=None))]
    fn grid_cells<'py>(&self, py: Python<'py>, level: usize, columns: Option<Vec<String>>) -> PyResult<Bound<'py, PyList>> {
        grid_cells_py(py, &self.inner, level, columns)
    }

    fn grid_geometries<'py>(&self, py: Python<'py>, level: usize) -> PyResult<Bound<'py, PyList>> {
        grid_geometries_py(py, &self.inner, level)
    }

    fn grid_parent<'py>(&self, py: Python<'py>, level: usize) -> PyResult<Bound<'py, PyAny>> {
        grid_parent_py(py, &self.inner, level)
    }

    /// Storage indexes of an irregular grid's cells at `level` whose boxes meet `bbox`
    /// (xmin, ymin, xmax, ymax), found through the grid's spatial index.
    fn cells_in_bbox<'py>(&self, py: Python<'py>, level: usize, bbox: [f64; 4]) -> PyResult<Bound<'py, PyAny>> {
        let Grid::Irregular(g) = &*self.inner else { return Err(value_error("cells_in_bbox needs an irregular grid")) };
        let v = py.detach(|| g.cells_in_bbox(level, bbox)).py()?;
        let n = v.len();
        to_numpy(py, v.into_iter().map(|i| i as i64).collect::<Vec<_>>(), &[n])
    }
}

fn grid_info(g: &Grid) -> Value {
    let mut v = json!({
        "type": g.kind(), "crs": gulfo::grid::crs_json(g.crs()).unwrap_or(Value::Null), "crs_epoch": g.crs_epoch(), "geographic": g.is_geographic(),
        "fingerprint": g.fingerprint(), "levels": g.levels(),
        "spatial_dims": g.spatial_dims(),
        "shapes": (0..=g.levels()).map(|l| g.spatial_shape(l)).collect::<Vec<_>>(),
    });
    if let Grid::Regular(r) = g {
        v["transform"] = json!(r.transform);
    }
    if let Grid::Subset(s) = g {
        v["indexes"] = json!(s.indexes);
        v["parent"] = grid_info(&s.grid);
    }
    v
}

/// The cells table of an irregular grid (or the rows of a subset's cells) at `level`: only
/// the named columns, if given.
fn grid_cells(g: &Grid, level: usize, columns: Option<&[&str]>) -> gulfo::Result<Table> {
    match g {
        Grid::Irregular(ig) => ig.cell_columns(level, columns),
        Grid::Subset(sg) => {
            if level > 0 {
                return Err(gulfo::Error::Value("a subset grid has no overview levels".into()));
            }
            Ok(grid_cells(&sg.grid, 0, columns)?.take(&sg.indexes))
        }
        Grid::Regular(_) => Err(gulfo::Error::Value("a regular grid has no cells table".into())),
    }
}

// --- arrays specs ---------------------------------------------------------------------------

/// Valid cells of a regular grid at `level` (None: every cell is valid).
fn grid_mask<'py>(py: Python<'py>, g: &Grid, level: usize) -> PyResult<Option<Bound<'py, PyAny>>> {
    let Grid::Regular(r) = g else { return Err(value_error("only regular grids have masks")) };
    if level > r.max_levels() {
        return Err(value_error(format!("the grid has {} overview levels", r.max_levels())));
    }
    let (h, w) = r.spatial_shape(level);
    r.mask(level).py()?.map(|m| to_numpy(py, m.to_vec(), &[h, w])).transpose()
}

fn grid_cells_py<'py>(py: Python<'py>, g: &Grid, level: usize, columns: Option<Vec<String>>) -> PyResult<Bound<'py, PyList>> {
    let names: Option<Vec<&str>> = columns.as_ref().map(|c| c.iter().map(String::as_str).collect());
    let t = py.detach(|| grid_cells(g, level, names.as_deref())).py()?;
    table_to_py(py, &t)
}

/// Each cell's geometry as WKB (None: no geometry).
fn grid_geometries(g: &Grid, level: usize) -> gulfo::Result<Vec<Option<Vec<u8>>>> {
    match g {
        Grid::Irregular(ig) => ig.geometries_wkb(level),
        Grid::Subset(sg) => {
            if level > 0 {
                return Err(gulfo::Error::Value("a subset grid has no overview levels".into()));
            }
            let mut all = grid_geometries(&sg.grid, 0)?;
            Ok(sg.indexes.iter().map(|&i| all[i].take()).collect())
        }
        Grid::Regular(_) => Err(gulfo::Error::Value("a regular grid has no cell geometries".into())),
    }
}

/// The level-`level` cell of each cell of level `level - 1` (irregular grids only).
fn grid_parent_py<'py>(py: Python<'py>, g: &Grid, level: usize) -> PyResult<Bound<'py, PyAny>> {
    let v = match g {
        Grid::Irregular(ig) => {
            if level > ig.levels() {
                return Err(value_error(format!("the grid has {} overview levels", ig.levels())));
            }
            py.detach(|| ig.parent(level)).py()?
        }
        Grid::Subset(_) => return Err(value_error("a subset grid has no overview levels")),
        Grid::Regular(_) => return Err(value_error("a regular grid has no parent table")),
    };
    let n = v.len();
    to_numpy(py, v, &[n])
}

fn grid_geometries_py<'py>(py: Python<'py>, g: &Grid, level: usize) -> PyResult<Bound<'py, PyList>> {
    let v = py.detach(|| grid_geometries(g, level)).py()?;
    PyList::new(py, v.iter().map(|b| b.as_ref().map(|b| PyBytes::new(py, b))))
}

fn scalar(v: &Bound<'_, PyAny>) -> PyResult<Scalar> {
    if let Ok(b) = v.extract::<bool>()
        && v.is_instance_of::<pyo3::types::PyBool>()
    {
        return Ok(Scalar::Bool(b));
    }
    if let Ok(i) = v.extract::<i64>() {
        return Ok(Scalar::Int(i));
    }
    if let Ok(u) = v.extract::<u64>() {
        return Ok(Scalar::UInt(u));
    }
    Ok(Scalar::Float(v.extract::<f64>().map_err(|_| value_error("fill_value must be a number or a bool"))?))
}

fn array_meta(a: &gulfo::Array) -> Value {
    json!({
        "dtype": a.dtype.name(),
        "dims": a.dims(),
        "chunks": a.chunks,
        "fill_value": a.fill_json,
        "levels": a.levels,
        "overview": a.overview,
        "n_entries": a.n_entries,
        "shapes": (0..=a.levels).map(|l| a.shape(l)).collect::<Vec<_>>(),
        "axes": a.axes.iter().map(|x| json!({"name": x.name, "sorted": x.sorted, "bounds": x.bounds.is_some(), "attrs": x.attrs})).collect::<Vec<_>>(),
        "pipelines": a.meta.get("pipelines"),
        "codec_selection": a.meta.get("codec_selection"),
        "attrs": a.attrs,
    })
}

// --- files ----------------------------------------------------------------------------------

/// An open Gulfo file. Methods take the array name; the Python `gulfo.File` wraps them.
#[pyclass(module = "gulfo._gulfo", name = "File")]
struct PyFile {
    inner: Mutex<Option<File>>,
}

fn new_file(f: File) -> PyFile {
    PyFile { inner: Mutex::new(Some(f)) }
}

fn closed() -> PyErr {
    value_error("the file is closed")
}

fn no_array(name: &str) -> PyErr {
    PyKeyError::new_err(format!("no array {name:?}"))
}

impl PyFile {
    fn lock(&self) -> PyResult<MutexGuard<'_, Option<File>>> {
        let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if g.is_none() {
            return Err(closed());
        }
        Ok(g)
    }

    /// Run `f` on the file without the GIL.
    fn with<T: Send>(&self, py: Python<'_>, f: impl FnOnce(&mut File) -> PyResult<T> + Send) -> PyResult<T> {
        py.detach(|| {
            let mut g = self.lock()?;
            f(g.as_mut().unwrap())
        })
    }

    fn dtype(&self, name: &str) -> PyResult<DType> {
        let g = self.lock()?;
        Ok(g.as_ref().unwrap().array(name).ok_or_else(|| no_array(name))?.dtype)
    }

    fn with_array<T: Send>(&self, py: Python<'_>, name: &str, f: impl FnOnce(&mut gulfo::Array) -> PyResult<T> + Send) -> PyResult<T> {
        self.with(py, |file| f(file.array_mut(name).ok_or_else(|| no_array(name))?))
    }
}

#[pymethods]
impl PyFile {
    /// (reads, requests, bytes) of the file's source so far; None once closed.
    fn io_stats(&self) -> Option<(u64, u64, u64)> {
        let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.as_ref().map(|f| {
            let s = f.source().stats();
            (s.reads, s.requests, s.bytes_read)
        })
    }

    #[getter]
    fn path(&self) -> PyResult<std::ffi::OsString> {
        // a str, which keeps the "//" of a URL (a pathlib.Path would not)
        Ok(self.lock()?.as_ref().unwrap().path.clone().into_os_string())
    }

    #[getter]
    fn closed(&self) -> bool {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).is_none()
    }

    /// Threads that decode and encode chunks.
    #[getter]
    fn workers(&self) -> PyResult<usize> {
        Ok(self.lock()?.as_ref().unwrap().workers())
    }

    #[setter]
    fn set_workers(&self, n: usize) -> PyResult<()> {
        self.lock()?.as_mut().unwrap().set_workers(n);
        Ok(())
    }

    /// Bytes of working memory for chunk work to aim for (None: no limit).
    #[getter]
    fn max_memory(&self) -> PyResult<Option<u64>> {
        Ok(self.lock()?.as_ref().unwrap().max_memory())
    }

    #[setter]
    fn set_max_memory(&self, n: Option<u64>) -> PyResult<()> {
        self.lock()?.as_mut().unwrap().set_max_memory(n);
        Ok(())
    }

    /// Array names, in file order.
    fn array_names(&self) -> PyResult<Vec<String>> {
        Ok(self.lock()?.as_ref().unwrap().arrays.iter().map(|a| a.name.clone()).collect())
    }

    /// `uuid`, `generation`, `created_by` and `written_by` (SPEC §2.4), as JSON.
    fn identity(&self) -> PyResult<String> {
        let g = self.lock()?;
        let f = g.as_ref().unwrap();
        let id = f.identity();
        Ok(json!({"uuid": id.uuid, "generation": id.generation, "created_by": id.created_by, "written_by": f.written_by}).to_string())
    }

    /// Use core codec steps only (never pcodec) for what this session writes from now on.
    fn set_core_only(&self, core: bool) -> PyResult<()> {
        let mut g = self.lock()?;
        g.as_mut().unwrap().set_core_only(core).py()
    }

    /// Choose a new file's UUID before its first commit.
    fn set_uuid(&self, uuid: &str) -> PyResult<()> {
        let mut g = self.lock()?;
        g.as_mut().unwrap().set_uuid(uuid).py()
    }

    /// The `written_by` of the manifests this session writes.
    fn set_written_by(&self, s: &str) -> PyResult<()> {
        let mut g = self.lock()?;
        g.as_mut().unwrap().written_by = s.to_string();
        Ok(())
    }

    /// Grid information as JSON.
    fn grid_info(&self) -> PyResult<String> {
        Ok(grid_info(&self.lock()?.as_ref().unwrap().grid).to_string())
    }

    /// Valid cells of a regular grid at `level` (None: every cell is valid).
    fn grid_mask<'py>(&self, py: Python<'py>, level: usize) -> PyResult<Option<Bound<'py, PyAny>>> {
        let g = self.lock()?.as_ref().unwrap().grid.clone();
        grid_mask(py, &g, level)
    }

    /// The cells table of an irregular grid (or subset) at `level`.
    #[pyo3(signature = (level, columns=None))]
    fn grid_cells<'py>(&self, py: Python<'py>, level: usize, columns: Option<Vec<String>>) -> PyResult<Bound<'py, PyList>> {
        let g = self.lock()?.as_ref().unwrap().grid.clone();
        grid_cells_py(py, &g, level, columns)
    }

    /// Each cell's geometry as WKB (None: no geometry), for an irregular grid (or subset).
    fn grid_geometries<'py>(&self, py: Python<'py>, level: usize) -> PyResult<Bound<'py, PyList>> {
        let g = self.lock()?.as_ref().unwrap().grid.clone();
        grid_geometries_py(py, &g, level)
    }

    /// The level-`level` cell of each cell of level `level - 1`, for an irregular grid.
    fn grid_parent<'py>(&self, py: Python<'py>, level: usize) -> PyResult<Bound<'py, PyAny>> {
        let g = self.lock()?.as_ref().unwrap().grid.clone();
        grid_parent_py(py, &g, level)
    }

    /// Make a new file an overlay crosswalk file (SPEC §3.8).
    fn set_overlay_crosswalk(
        &self,
        py: Python<'_>,
        target: String,
        source_cells: PyReadonlyArray1<'_, i32>,
        target_cells: PyReadonlyArray1<'_, i32>,
        area: PyReadonlyArray1<'_, f64>,
    ) -> PyResult<()> {
        let (s, t, a) = (source_cells.as_array().to_vec(), target_cells.as_array().to_vec(), area.as_array().to_vec());
        self.with(py, |f| f.set_overlay_crosswalk(&target, &s, &t, &a).py())
    }

    /// Make a new file a zones crosswalk file (SPEC §3.8).
    fn set_zones_crosswalk(&self, py: Python<'_>, target: String, array: String, pixels: PyReadonlyArray1<'_, i64>) -> PyResult<()> {
        let p = pixels.as_array().to_vec();
        self.with(py, |f| f.set_zones_crosswalk(&target, &array, &p).py())
    }

    /// File attributes as JSON.
    fn attrs(&self) -> PyResult<String> {
        Ok(self.lock()?.as_ref().unwrap().attrs().to_string())
    }

    fn set_attrs(&self, attrs: &str) -> PyResult<()> {
        let v = parse_json(attrs, "attrs")?;
        if !v.is_object() {
            return Err(value_error("attrs must be a dict"));
        }
        *self.lock()?.as_mut().unwrap().attrs_mut() = v;
        Ok(())
    }

    fn set_compaction(&self, threshold: Option<f64>, merge_full: bool) -> PyResult<()> {
        let mut g = self.lock()?;
        let f = g.as_mut().unwrap();
        f.compact_threshold = threshold;
        f.merge_full = merge_full;
        Ok(())
    }

    /// (size, live, dead) bytes.
    fn space(&self, py: Python<'_>) -> PyResult<(u64, u64, u64)> {
        self.with(py, |f| f.space().py().map(|s| (s.size, s.live, s.dead)))
    }

    fn flush(&self, py: Python<'_>) -> PyResult<()> {
        self.with(py, |f| f.flush().py())
    }

    /// Flush (when writing) and close; closing twice is allowed.
    fn close(&self, py: Python<'_>) -> PyResult<()> {
        py.detach(|| {
            let f = self.inner.lock().unwrap_or_else(|e| e.into_inner()).take();
            f.map_or(Ok(()), |f| f.close().py())
        })
    }

    /// An array's metadata as JSON.
    fn array_meta(&self, name: &str) -> PyResult<String> {
        let g = self.lock()?;
        let a = g.as_ref().unwrap().array(name).ok_or_else(|| no_array(name))?;
        Ok(array_meta(a).to_string())
    }

    /// Replace an array's attributes (SPEC §2.7), written at the next flush.
    fn set_array_attrs(&self, name: &str, attrs: &str) -> PyResult<()> {
        let v = parse_json(attrs, "attrs")?;
        if !v.is_object() {
            return Err(value_error("attrs must be a dict"));
        }
        let mut g = self.lock()?;
        let f = g.as_mut().unwrap();
        f.check_writable().py()?;
        f.array_mut(name).ok_or_else(|| no_array(name))?.attrs = v;
        Ok(())
    }

    /// The values of an axis, as a column dict.
    fn axis<'py>(&self, py: Python<'py>, name: &str, axis: &str) -> PyResult<Bound<'py, PyDict>> {
        let g = self.lock()?;
        let a = g.as_ref().unwrap().array(name).ok_or_else(|| no_array(name))?;
        let x = a.axis(axis).ok_or_else(|| PyKeyError::new_err(format!("array {name:?} has no axis {axis:?}")))?;
        column_to_py(py, &x.values)
    }

    /// The `(start, end)` bounds of an axis, as column dicts, or None.
    fn axis_bounds<'py>(&self, py: Python<'py>, name: &str, axis: &str) -> PyResult<Option<(Bound<'py, PyDict>, Bound<'py, PyDict>)>> {
        let g = self.lock()?;
        let a = g.as_ref().unwrap().array(name).ok_or_else(|| no_array(name))?;
        let x = a.axis(axis).ok_or_else(|| PyKeyError::new_err(format!("array {name:?} has no axis {axis:?}")))?;
        x.bounds.as_ref().map(|(s, e)| Ok((column_to_py(py, s)?, column_to_py(py, e)?))).transpose()
    }

    fn catalog<'py>(&self, py: Python<'py>, name: &str) -> PyResult<Bound<'py, PyList>> {
        let t = self.with_array(py, name, |a| a.catalog().py())?;
        table_to_py(py, &t)
    }

    /// Coverage rows (SPEC §2.4): `[e0, e1, a0, a1, ...]` per box, as an int64 array of shape
    /// (rows, 2 + 2 * axes).
    fn coverage<'py>(&self, py: Python<'py>, name: &str) -> PyResult<Bound<'py, PyAny>> {
        let (rows, w) = self.with_array(py, name, |a| Ok((a.coverage().py()?, 2 + 2 * a.axes.len())))?;
        let n = rows.len();
        to_numpy(py, rows.concat(), &[n, w])
    }

    /// The cross product of per-dimension positions at `level`.
    fn read<'py>(&self, py: Python<'py>, name: &str, idx: Vec<PyReadonlyArray1<'py, i64>>, level: usize) -> PyResult<Bound<'py, PyAny>> {
        let idx = positions(idx)?;
        let out = self.with_array(py, name, |a| a.read_positions(&idx, level).py())?;
        nd_to_numpy(py, out)
    }

    /// `read` into `out`, a writeable C-contiguous array of the selection's shape and the
    /// array's dtype (not bool); false, reading nothing, for any other `out`.
    fn read_into(
        &self,
        py: Python<'_>,
        name: &str,
        idx: Vec<PyReadonlyArray1<'_, i64>>,
        level: usize,
        out: &Bound<'_, PyAny>,
    ) -> PyResult<bool> {
        fn go<T: Element>(
            f: &PyFile,
            py: Python<'_>,
            name: &str,
            idx: &[Vec<usize>],
            level: usize,
            out: &Bound<'_, PyAny>,
            wrap: for<'a> fn(&'a mut [T]) -> DataMut<'a>,
        ) -> PyResult<bool> {
            let Ok(mut a) = out.extract::<PyReadwriteArrayDyn<T>>() else { return Ok(false) };
            // (as_slice_mut also takes Fortran order)
            if !a.is_c_contiguous() {
                return Ok(false);
            }
            let Ok(v) = a.as_slice_mut() else { return Ok(false) };
            let d = wrap(v);
            f.with_array(py, name, |arr| arr.read_positions_into(idx, level, d).py())?;
            Ok(true)
        }
        let idx = positions(idx)?;
        let (i, n) = (&idx[..], name);
        match self.dtype(name)? {
            DType::Bool => Ok(false),
            DType::Int8 => go(self, py, n, i, level, out, |v| DataMut::Int8(v)),
            DType::Int16 => go(self, py, n, i, level, out, |v| DataMut::Int16(v)),
            DType::Int32 => go(self, py, n, i, level, out, |v| DataMut::Int32(v)),
            DType::Int64 => go(self, py, n, i, level, out, |v| DataMut::Int64(v)),
            DType::UInt8 => go(self, py, n, i, level, out, |v| DataMut::UInt8(v)),
            DType::UInt16 => go(self, py, n, i, level, out, |v| DataMut::UInt16(v)),
            DType::UInt32 => go(self, py, n, i, level, out, |v| DataMut::UInt32(v)),
            DType::UInt64 => go(self, py, n, i, level, out, |v| DataMut::UInt64(v)),
            DType::Float32 => go(self, py, n, i, level, out, |v| DataMut::Float32(v)),
            DType::Float64 => go(self, py, n, i, level, out, |v| DataMut::Float64(v)),
        }
    }

    fn read_chunk<'py>(&self, py: Python<'py>, name: &str, coords: Vec<usize>, level: usize) -> PyResult<Bound<'py, PyAny>> {
        let out = self.with_array(py, name, |a| a.read_chunk(&coords, level).py())?;
        nd_to_numpy(py, out)
    }

    #[allow(clippy::too_many_arguments)]
    #[pyo3(signature = (name, dtype, chunks, axes, fill_value, overview, overview_levels, overview_decimals, pipelines, codec_selection, attrs))]
    fn create_array(
        &self,
        py: Python<'_>,
        name: &str,
        dtype: &str,
        chunks: Vec<usize>,
        axes: Vec<PyAxis<'_>>,
        fill_value: Option<Bound<'_, PyAny>>,
        overview: Option<&str>,
        overview_levels: Option<usize>,
        overview_decimals: Bound<'_, PyAny>,
        pipelines: Option<&str>,
        codec_selection: &str,
        attrs: &str,
    ) -> PyResult<()> {
        let mut s = ArraySpec::new(DType::parse(dtype).py()?, &chunks);
        for (n, values, sorted, bounds, attrs) in &axes {
            let mut a = gulfo::AxisSpec::new(n, column_from_py(values)?, *sorted);
            if let Some((b0, b1)) = bounds {
                a = a.bounds(column_from_py(b0)?, column_from_py(b1)?);
            }
            if let Some(j) = attrs {
                match serde_json::from_str(j).map_err(|e| value_error(e.to_string()))? {
                    Value::Object(m) => a = a.attrs(m),
                    _ => return Err(value_error(format!("axis {n:?} attrs must be a dict"))),
                }
            }
            s = s.axis_spec(a);
        }
        s.fill_value = fill_value.as_ref().map(scalar).transpose()?;
        s.overview = overview.map(Method::parse).transpose().py()?;
        s.overview_levels = overview_levels;
        s.overview_decimals = if overview_decimals.is_none() {
            Decimals::None
        } else if let Ok(x) = overview_decimals.extract::<String>() {
            if x != "auto" {
                return Err(value_error(format!("overview_decimals must be 'auto', None or an int, not {x:?}")));
            }
            Decimals::Auto
        } else {
            let p: i32 = overview_decimals.extract().map_err(|_| value_error("overview_decimals must be 'auto', None or an int"))?;
            if p < 0 || overview_decimals.is_instance_of::<pyo3::types::PyBool>() {
                return Err(value_error("overview_decimals must be a non-negative int"));
            }
            Decimals::Places(p)
        };
        if let Some(p) = pipelines {
            s.pipelines = Some(pipelines_from_json(Some(&parse_json(p, "pipelines")?)).py()?);
        }
        s.codec_selection = Selection::parse(codec_selection).py()?;
        s.attrs = parse_json(attrs, "attrs")?;
        self.with(py, |f| f.create_array(name, s).py().map(|_| ()))
    }

    /// Append catalog rows and optionally their data; returns the first new entry.
    #[pyo3(signature = (name, columns, rows, data=None))]
    fn append(
        &self,
        py: Python<'_>,
        name: &str,
        columns: &Bound<'_, PyList>,
        rows: usize,
        data: Option<Bound<'_, PyAny>>,
    ) -> PyResult<usize> {
        let cat = table_from_py(columns, rows)?;
        let dtype = self.dtype(name)?;
        match data {
            Some(d) => with_numpy(&d, dtype, |nd| self.with_array(py, name, |a| a.append_view(&cat, Some(nd)).py())),
            None => self.with_array(py, name, |a| a.append(&cat, None).py()),
        }
    }

    fn write(
        &self,
        py: Python<'_>,
        name: &str,
        data: &Bound<'_, PyAny>,
        entry: usize,
        axis_starts: Vec<(String, usize)>,
        window_origin: (usize, usize),
    ) -> PyResult<()> {
        with_numpy(data, self.dtype(name)?, |nd| {
            self.with_array(py, name, |a| {
                let starts: Vec<(&str, usize)> = axis_starts.iter().map(|(n, s)| (n.as_str(), *s)).collect();
                a.write_view(nd, entry, &starts, window_origin).py()
            })
        })
    }

    #[pyo3(signature = (name, axis, values, bounds=None))]
    fn extend_axis(
        &self,
        py: Python<'_>,
        name: &str,
        axis: &str,
        values: &Bound<'_, PyAny>,
        bounds: Option<(Bound<'_, PyAny>, Bound<'_, PyAny>)>,
    ) -> PyResult<()> {
        let c = column_from_py(values)?;
        let b = bounds.map(|(s, e)| Ok::<_, PyErr>((column_from_py(&s)?, column_from_py(&e)?))).transpose()?;
        self.with_array(py, name, |a| a.extend_axis_with_bounds(axis, &c, b.as_ref().map(|(s, e)| (s, e))).py())
    }
}

/// A transport that calls a Python function with a batch of `(url, range or None)` requests,
/// or `(url, None, body)` for a POST of a JSON body (to a Gulfo server); it returns one `(status, Content-Range or None, bytes)` tuple or exception per request.
/// An exception raised by the function fails the whole batch.
struct PyTransport(Py<PyAny>);

impl gulfo::Transport for PyTransport {
    fn fetch(&self, requests: &[gulfo::Request]) -> Vec<gulfo::Result<gulfo::Response>> {
        let ext = |e: PyErr| gulfo::Error::External(Box::new(e));
        Python::attach(|py| {
            let batch = requests.iter().map(|r| match &r.body {
                Some(b) => (r.url.as_str(), None::<&str>, PyBytes::new(py, b)).into_pyobject(py).map(|t| t.into_any()),
                None => (r.url.as_str(), r.range.as_deref()).into_pyobject(py).map(|t| t.into_any()),
            });
            let out = match batch
                .collect::<PyResult<Vec<_>>>()
                .and_then(|batch| self.0.bind(py).call1((batch,)))
                .and_then(|o| o.extract::<Vec<Bound<'_, PyAny>>>())
            {
                Ok(out) => out,
                Err(e) => return requests.iter().map(|_| Err(ext(e.clone_ref(py)))).collect(),
            };
            if out.len() != requests.len() {
                let m = format!("fetch returned {} responses to {} requests", out.len(), requests.len());
                return requests.iter().map(|_| Err(ext(value_error(m.clone())))).collect();
            }
            out.iter()
                .map(|o| {
                    if o.is_instance_of::<PyBaseException>() {
                        return Err(ext(PyErr::from_value(o.clone())));
                    }
                    let (status, content_range, body): (u16, Option<String>, Bound<'_, PyBytes>) = o.extract().map_err(|_| {
                        ext(PyTypeError::new_err("fetch must return (status, content_range, bytes) or an exception per request"))
                    })?;
                    Ok(gulfo::Response { status, content_range, body: body.as_bytes().to_vec() })
                })
                .collect()
        })
    }
}

/// `HttpOptions` from a dict of `tail`, `gap`, `workers`, `max_request`, `cache`, `timeout`,
/// `proxy` (None for the environment's, "" for none, or a proxy URL), `direct` (read a Gulfo
/// server's files rather than asking it for selections) and `fetch` (a function
/// that makes the requests, see `PyTransport`).
fn http_options(d: &Bound<'_, PyDict>) -> PyResult<gulfo::HttpOptions> {
    let mut o = gulfo::HttpOptions::default();
    for (k, v) in d.iter() {
        match k.extract::<String>()?.as_str() {
            "tail" => o.tail = v.extract()?,
            "gap" => o.gap = v.extract()?,
            "workers" => o.workers = v.extract()?,
            "max_request" => o.max_request = v.extract()?,
            "cache" => o.cache = v.extract()?,
            "timeout" => o.timeout = v.extract()?,
            "proxy" => o.proxy = v.extract()?,
            "direct" => o.direct = v.extract()?,
            "fetch" if v.is_none() => o.transport = None,
            "fetch" if v.is_callable() => o.transport = Some(Arc::new(PyTransport(v.unbind()))),
            "fetch" => return Err(PyTypeError::new_err("reader option fetch must be callable")),
            k => return Err(value_error(format!("unknown reader option {k:?}"))),
        }
    }
    Ok(o)
}

#[pyfunction]
#[pyo3(signature = (path, mode="r", grids=None, compact_threshold=None, merge_full=false, reader_options=None))]
fn open(
    py: Python<'_>,
    path: PathBuf,
    mode: &str,
    grids: Option<PyRef<'_, PyGrids>>,
    compact_threshold: Option<f64>,
    merge_full: bool,
    reader_options: Option<&Bound<'_, PyDict>>,
) -> PyResult<PyFile> {
    let g = resolver(grids);
    let http = reader_options.map(http_options).transpose()?.unwrap_or_default();
    let mut f = py.detach(|| match mode {
        "r" => File::open_with(&path, &g, &http).py(),
        "a" => File::open_append(&path, &g).py(),
        m => Err(value_error(format!("mode must be 'r' or 'a', not {m:?}"))),
    })?;
    f.compact_threshold = compact_threshold;
    f.merge_full = merge_full;
    Ok(new_file(f))
}

/// Create a file with a new regular grid.
fn vec_of<T: Element + Copy>(d: &Bound<'_, PyDict>, key: &str) -> PyResult<Vec<T>> {
    let v = d.get_item(key)?.ok_or_else(|| PyKeyError::new_err(key.to_string()))?;
    Ok(v.extract::<PyReadonlyArray1<'_, T>>()?.as_array().to_vec())
}

fn usizes(v: Vec<i64>, what: &str) -> PyResult<Vec<usize>> {
    v.into_iter().map(|x| usize::try_from(x).map_err(|_| value_error(format!("negative {what}")))).collect()
}

/// Rings of a coverage from a dict of numpy arrays: coords (flat x, y pairs), coord_ring,
/// ring_part, ring_face (int64) and present (bool).
fn new_rings(d: &Bound<'_, PyDict>) -> PyResult<NewCells> {
    let flat: Vec<f64> = vec_of(d, "coords")?;
    if !flat.len().is_multiple_of(2) {
        return Err(value_error("coords needs x, y pairs"));
    }
    Ok(NewCells::Topology {
        coords: flat.as_chunks::<2>().0.iter().map(|c| [c[0], c[1]]).collect(),
        coord_ring: usizes(vec_of(d, "coord_ring")?, "ring index")?,
        ring_part: usizes(vec_of(d, "ring_part")?, "part index")?,
        ring_face: usizes(vec_of(d, "ring_face")?, "face index")?,
        present: vec_of(d, "present")?,
    })
}

/// WKB of a coverage as it decodes from its topology encoding (`rings` as for
/// `create_irregular`), with coordinates in units of `quantum` from `origin`.
#[pyfunction]
fn topology_roundtrip<'py>(py: Python<'py>, rings: Bound<'py, PyDict>, quantum: f64, origin: [f64; 2]) -> PyResult<Bound<'py, PyList>> {
    let NewCells::Topology { coords, coord_ring, ring_part, ring_face, present } = new_rings(&rings)? else { unreachable!() };
    let wkb = py
        .detach(|| -> gulfo::Result<Vec<Option<Vec<u8>>>> {
            let r = gulfo::topology::Rings { coords: &coords, coord_ring: &coord_ring, ring_part: &ring_part, ring_face: &ring_face };
            let (arcs, faces) = gulfo::topology::encode(&r, &present, quantum, origin)?;
            let blob = gulfo::topology::arcs_blob(&arcs)?;
            let geoms = gulfo::topology::decode_faces(&gulfo::topology::faces_column(&faces), &blob, origin, quantum)?;
            Ok(geoms.iter().map(|g| g.as_ref().map(gulfo::topology::to_wkb)).collect())
        })
        .py()?;
    PyList::new(py, wkb.iter().map(|b| b.as_ref().map(|b| PyBytes::new(py, b))))
}

/// Create a file with a new irregular grid. `levels` holds a dict per level: numpy arrays
/// ids, area, x, y, xmin, ymin, xmax, ymax, parent (overview levels), either `rings`
/// (topology; see `new_rings`) or `wkb` (a list of bytes or None), and optionally
/// `attributes`, a list of column dicts of further cells-table columns.
#[pyfunction]
#[allow(clippy::too_many_arguments)]
#[pyo3(signature = (path, crs, topology, order, group_rows, levels, attrs, stream, crs_epoch=None, core_only=false))]
fn create_irregular(
    py: Python<'_>,
    path: PathBuf,
    crs: &str,
    topology: Option<&str>,
    order: &str,
    group_rows: usize,
    levels: Vec<Bound<'_, PyDict>>,
    attrs: &str,
    stream: bool,
    crs_epoch: Option<f64>,
    core_only: bool,
) -> PyResult<PyFile> {
    let mut lv = Vec::with_capacity(levels.len());
    for d in &levels {
        let cells = if let Some(r) = d.get_item("rings")? {
            new_rings(r.cast::<PyDict>()?)?
        } else {
            let w = d.get_item("wkb")?.ok_or_else(|| value_error("a level needs rings or wkb"))?;
            NewCells::Wkb(w.extract::<Vec<Option<Vec<u8>>>>()?)
        };
        lv.push(NewLevel {
            ids: vec_of(d, "ids")?,
            area: vec_of(d, "area")?,
            x: vec_of(d, "x")?,
            y: vec_of(d, "y")?,
            bounds: [vec_of(d, "xmin")?, vec_of(d, "ymin")?, vec_of(d, "xmax")?, vec_of(d, "ymax")?],
            parent: if d.contains("parent")? { Some(vec_of(d, "parent")?) } else { None },
            cells,
            attributes: match d.get_item("attributes")? {
                Some(a) => a.cast::<PyList>()?.iter().map(|c| column_from_py(&c)).collect::<PyResult<_>>()?,
                None => Vec::new(),
            },
        });
    }
    let g = NewIrregular {
        crs: crs.to_string(),
        crs_epoch,
        topology: topology.map(|t| parse_json(t, "topology")).transpose()?,
        order: parse_json(order, "order")?,
        group_rows,
        levels: lv,
    };
    let attrs = parse_json(attrs, "attrs")?;
    Ok(new_file(py.detach(|| File::create_with(&path, NewGrid::Irregular(g), attrs, CreateOptions { stream, core_only })).py()?))
}

#[pyfunction]
#[allow(clippy::too_many_arguments)]
#[pyo3(signature = (path, crs, transform, shape, mask, levels, attrs, stream, crs_epoch=None, core_only=false))]
fn create_regular(
    py: Python<'_>,
    path: PathBuf,
    crs: &str,
    transform: [f64; 6],
    shape: (usize, usize),
    mask: Option<Bound<'_, PyAny>>,
    levels: Option<usize>,
    attrs: &str,
    stream: bool,
    crs_epoch: Option<f64>,
    core_only: bool,
) -> PyResult<PyFile> {
    let mask = match mask {
        Some(m) => {
            let (d, s) = numpy_to_data(&m, DType::Bool)?;
            if s != [shape.0, shape.1] {
                return Err(value_error("mask shape does not match grid shape"));
            }
            let Data::Bool(v) = d else { unreachable!() };
            Some(v.into_iter().map(|b| b != 0).collect())
        }
        None => None,
    };
    let mut g = RegularGrid::new(crs, transform, shape, mask, levels).py()?;
    g.crs_epoch = crs_epoch;
    let attrs = parse_json(attrs, "attrs")?;
    Ok(new_file(py.detach(|| File::create_with(&path, NewGrid::Regular(g), attrs, CreateOptions { stream, core_only })).py()?))
}

/// Create a file on the grid of another file: embedded, referenced, or (with `cells`) a
/// reference to some of its level-0 cells.
#[pyfunction]
#[allow(clippy::too_many_arguments)]
#[pyo3(signature = (path, source, reference, cells, attrs, stream, core_only=false))]
fn create_on_grid(
    py: Python<'_>,
    path: PathBuf,
    source: &Bound<'_, PyAny>,
    reference: bool,
    cells: Option<PyReadonlyArray1<'_, i64>>,
    attrs: &str,
    stream: bool,
    core_only: bool,
) -> PyResult<PyFile> {
    let opts = CreateOptions { stream, core_only };
    let cells = cells.map(|c| c.as_array().to_vec());
    let attrs = parse_json(attrs, "attrs")?;
    // the grid of an open file or collection (already resolved, even if the file references
    // it) or a resolved grid, or that of the file at a path
    let open = grid_of(source)?;
    let grid_path: Option<PathBuf> = if open.is_none() { Some(source.extract()?) } else { None };
    let f = py.detach(|| {
        let grid = match open {
            Some(g) => g,
            None => File::open(grid_path.as_ref().unwrap(), &Grids::none()).py()?.grid.clone(),
        };
        let ng = match (cells, reference) {
            (Some(ids), true) => NewGrid::Subset(grid, ids),
            (Some(_), false) => return Err(value_error("a subset of cells must reference its grid")),
            (None, true) => NewGrid::Reference(grid),
            (None, false) => NewGrid::Embed(grid),
        };
        File::create_with(&path, ng, attrs, opts).py()
    })?;
    Ok(new_file(f))
}

/// Compact `src` in place or into `dst`; returns (size_before, size_after, rewritten).
#[pyfunction]
#[allow(clippy::too_many_arguments)]
#[pyo3(signature = (src, dst, slack, merge, grids, workers=None, max_memory=None, spatial_major=false, share_chunks=false))]
fn compact(
    py: Python<'_>,
    src: PathBuf,
    dst: Option<PathBuf>,
    slack: f64,
    merge: &str,
    grids: Option<PyRef<'_, PyGrids>>,
    workers: Option<usize>,
    max_memory: Option<u64>,
    spatial_major: bool,
    share_chunks: bool,
) -> PyResult<(u64, u64, u64)> {
    let merge = match merge {
        "all" => Merge::All,
        "full" => Merge::Full,
        "none" => Merge::None,
        m => return Err(value_error(format!("merge must be True, False or 'full', not {m:?}"))),
    };
    let g = resolver(grids);
    let opts = gulfo::CompactOptions { workers: workers.unwrap_or_else(gulfo::default_workers), max_memory, spatial_major, share_chunks };
    let st = py.detach(|| gulfo::compact_opts(&src, dst.as_deref(), slack, merge, &g, &opts)).py()?;
    Ok((st.size_before, st.size_after, st.rewritten))
}

/// An in-place compaction that stops before replaying its journal, as a crash would (for tests).
#[pyfunction]
fn _compact_journal_only(py: Python<'_>, src: PathBuf, grids: Option<PyRef<'_, PyGrids>>) -> PyResult<()> {
    let g = resolver(grids);
    py.detach(|| gulfo::compact_journal_only(&src, 0.01, Merge::All, &g)).py()?;
    Ok(())
}

/// Take the write lock and release it, which replays (or deletes) a leftover journal (for tests).
#[pyfunction]
fn _replay_journal(py: Python<'_>, path: PathBuf) -> PyResult<()> {
    py.detach(|| gulfo::container::WriteLock::acquire(&path, false).map(drop)).py()?;
    Ok(())
}

/// A NumPy array's dtype name, as a Gulfo data type.
fn dtype_of(obj: &Bound<'_, PyAny>) -> PyResult<DType> {
    let name: String = obj.getattr("dtype")?.getattr("name")?.extract()?;
    DType::parse(&name).py()
}

/// Encode `data` with one pipeline (JSON): the stored bytes, or None if it doesn't apply (for benchmarks).
#[pyfunction]
fn _encode<'py>(py: Python<'py>, data: &Bound<'py, PyAny>, pipeline: &str) -> PyResult<Option<Bound<'py, PyBytes>>> {
    let (d, shape) = numpy_to_data(data, dtype_of(data)?)?;
    let v: Value = serde_json::from_str(pipeline).map_err(|e| value_error(e.to_string()))?;
    let p = gulfo::codecs::Pipeline::from_json(&v).py()?;
    let b = gulfo::codecs::encode(&d, &shape, &p).py()?;
    Ok(b.map(|b| PyBytes::new(py, &b)))
}

/// Encode `data` with the best of `pipelines` (JSON list) under a selection mode: (index, bytes) (for benchmarks).
#[pyfunction]
#[pyo3(signature = (data, pipelines, mode="ranked"))]
fn _encode_best<'py>(py: Python<'py>, data: &Bound<'py, PyAny>, pipelines: &str, mode: &str) -> PyResult<(usize, Bound<'py, PyBytes>)> {
    let (d, shape) = numpy_to_data(data, dtype_of(data)?)?;
    let v: Value = serde_json::from_str(pipelines).map_err(|e| value_error(e.to_string()))?;
    let ps = pipelines_from_json(Some(&v)).py()?;
    let fallback = ps.len().saturating_sub(1);
    let (i, b) = gulfo::codecs::encode_best(&d, &shape, &ps, Selection::parse(mode).py()?, fallback, false).py()?;
    Ok((i, PyBytes::new(py, &b)))
}

/// The default pipelines (JSON) for an array of `sample`'s dtype with a time-like axis (for benchmarks).
#[pyfunction]
#[pyo3(signature = (sample, axis=Some(1), core_only=false))]
fn _default_pipelines(sample: &Bound<'_, PyAny>, axis: Option<usize>, core_only: bool) -> PyResult<String> {
    let dtype = dtype_of(sample)?;
    let (d, _) = numpy_to_data(sample, dtype)?;
    let ps = gulfo::codecs::default_pipelines(dtype, axis, Some(&d), core_only);
    Ok(Value::Array(ps.iter().map(|p| p.to_json()).collect()).to_string())
}

/// Encode a table (columns as from `_table.to_native`) as a BLOB payload (for benchmarks).
#[pyfunction]
#[pyo3(signature = (columns, rows, group_rows=None))]
fn _encode_table<'py>(
    py: Python<'py>,
    columns: &Bound<'py, PyList>,
    rows: usize,
    group_rows: Option<usize>,
) -> PyResult<Bound<'py, PyBytes>> {
    let t = table_from_py(columns, rows)?;
    Ok(PyBytes::new(py, &gulfo::table::encode(&t, group_rows).py()?))
}

/// Decode a BLOB table payload and return its row count (for timing the decoder in benchmarks).
#[pyfunction]
fn _decode_table(py: Python<'_>, payload: &[u8]) -> PyResult<usize> {
    py.detach(|| gulfo::table::decode(payload).map(|t| t.rows)).py()
}

/// Turn compaction's reuse of a neighbouring chunk's pipeline on or off (for benchmarks).
#[pyfunction]
fn _set_pipeline_hints(on: bool) {
    gulfo::compact::set_pipeline_hints(on);
}

// --- analyses -------------------------------------------------------------------------------

/// A built analysis (ANALYSIS.md): its outputs read like arrays, computed on read.
#[pyclass(module = "gulfo._gulfo", name = "Analysis", frozen)]
struct PyAnalysis {
    inner: gulfo::analysis::plan::Analysis,
}

impl PyAnalysis {
    fn schema(&self, name: &str) -> PyResult<&gulfo::analysis::plan::Schema> {
        self.inner.schema(name).map_err(|_| PyKeyError::new_err(format!("no output {name:?}")))
    }
}

#[pymethods]
impl PyAnalysis {
    /// The analysis hash: sha256 of its canonical form (ANALYSIS.md §10).
    #[getter]
    fn hash(&self) -> String {
        self.inner.hash.clone()
    }

    #[getter]
    fn title(&self) -> Option<String> {
        self.inner.title.clone()
    }

    /// `id`, `description`, `attrs`, parameter values and inputs, as JSON.
    fn info(&self) -> String {
        let a = &self.inner;
        let inputs: Vec<Value> = a.inputs.iter().map(|i| json!({"name": i.name, "dataset": i.dataset, "href": i.href})).collect();
        json!({"id": a.id, "description": a.description, "attrs": a.attrs, "params": a.params, "inputs": inputs}).to_string()
    }

    /// The step that removed catalog column or axis `column` before output `name`, if any.
    fn removed_by(&self, name: &str, column: &str) -> PyResult<Option<String>> {
        self.inner.removed_by(name, column).py()
    }

    fn output_names(&self) -> Vec<String> {
        self.inner.outputs.iter().map(|o| o.name.clone()).collect()
    }

    /// The grid of an output.
    fn grid(&self, name: &str) -> PyResult<PyGrid> {
        Ok(PyGrid { inner: self.schema(name)?.grid.clone() })
    }

    fn array_meta(&self, name: &str) -> PyResult<String> {
        let s = self.schema(name)?;
        let mut dims = vec!["entry".to_string()];
        dims.extend(s.axes.iter().map(|x| x.name.clone()));
        dims.extend(s.grid.spatial_dims().iter().map(|d| d.to_string()));
        Ok(json!({
            "dtype": s.dtype.name(),
            "dims": dims,
            "chunks": s.chunks,
            "fill_value": s.fill.map(|f| f.to_json()),
            "levels": s.levels,
            "overview": s.overview,
            "exact_from_inputs": self.inner.output(name).map(|o| o.exact).unwrap_or(false),
            "n_entries": s.shape(0)[0],
            "shapes": (0..=s.levels).map(|l| s.shape(l)).collect::<Vec<_>>(),
            "axes": s.axes.iter().map(|x| json!({"name": x.name, "sorted": x.sorted, "attrs": x.attrs})).collect::<Vec<_>>(),
            "attrs": s.attrs,
        })
        .to_string())
    }

    fn axis<'py>(&self, py: Python<'py>, name: &str, axis: &str) -> PyResult<Bound<'py, PyDict>> {
        let s = self.schema(name)?;
        let x =
            s.axes.iter().find(|x| x.name == axis).ok_or_else(|| PyKeyError::new_err(format!("output {name:?} has no axis {axis:?}")))?;
        column_to_py(py, &x.values)
    }

    fn catalog<'py>(&self, py: Python<'py>, name: &str) -> PyResult<Bound<'py, PyList>> {
        table_to_py(py, &self.schema(name)?.catalog)
    }

    /// Read positions of an output at `level`; `prefer` is "exact" or "speed" (ANALYSIS.md §10).
    #[pyo3(signature = (name, idx, level, prefer="exact"))]
    fn read<'py>(
        &self,
        py: Python<'py>,
        name: &str,
        idx: Vec<PyReadonlyArray1<'py, i64>>,
        level: usize,
        prefer: &str,
    ) -> PyResult<Bound<'py, PyAny>> {
        let idx = positions(idx)?;
        let prefer = gulfo::analysis::levels::Prefer::parse(prefer).py()?;
        let out = py.detach(|| self.inner.read_with(name, &idx, level, prefer)).py()?;
        nd_to_numpy(py, out)
    }

    /// Whether a read at `level` with `prefer` gives exact values.
    fn is_exact(&self, name: &str, level: usize, prefer: &str) -> PyResult<bool> {
        let prefer = gulfo::analysis::levels::Prefer::parse(prefer).py()?;
        self.inner.is_exact(name, level, prefer).py()
    }

    /// Write every output to a Gulfo file at `path` (by default the library's cache) and use
    /// it for exact reads; returns the path.
    #[pyo3(signature = (path=None))]
    fn materialize(&self, py: Python<'_>, path: Option<std::path::PathBuf>) -> PyResult<String> {
        let path = match path.or_else(|| self.inner.cache.clone()) {
            Some(p) => p,
            None => return Err(PyValueError::new_err("the analysis isn't from a library: give a path")),
        };
        py.detach(|| self.inner.materialize(&path)).py()?;
        if !self.inner.use_materialized(&path) {
            return Err(PyValueError::new_err(format!("{} isn't a fresh result after materializing", path.display())));
        }
        Ok(path.to_string_lossy().into_owned())
    }

    /// Whether a fresh materialized result serves exact reads.
    #[getter]
    fn materialized(&self) -> bool {
        self.inner.materialized().is_some()
    }

    /// Use the result materialized at `path` if it is fresh; returns whether it was.
    fn use_materialized(&self, path: std::path::PathBuf) -> bool {
        self.inner.use_materialized(&path)
    }
}

// --- browsing ----------------------------------------------------------------------------

/// A browsing session (`gulfo_browse::Browser`): JSON text in and out.
#[pyclass(module = "gulfo._gulfo", name = "Browser", frozen)]
struct PyBrowser {
    inner: gulfo_browse::Browser,
}

fn prefer(p: &str) -> PyResult<gulfo::analysis::levels::Prefer> {
    gulfo::analysis::levels::Prefer::parse(p).py()
}

#[pymethods]
impl PyBrowser {
    #[new]
    #[pyo3(signature = (location, reader_options=None))]
    fn new(py: Python<'_>, location: PathBuf, reader_options: Option<&Bound<'_, PyDict>>) -> PyResult<PyBrowser> {
        let http = reader_options.map(http_options).transpose()?.unwrap_or_default();
        Ok(PyBrowser { inner: py.detach(|| gulfo_browse::Browser::open(&location, http)).py()? })
    }

    /// A session over an analysis document's text.
    #[staticmethod]
    #[pyo3(signature = (text, json_doc, base, library=None, id="analysis", reader_options=None))]
    fn from_analysis(
        py: Python<'_>,
        text: &str,
        json_doc: bool,
        base: PathBuf,
        library: Option<PathBuf>,
        id: &str,
        reader_options: Option<&Bound<'_, PyDict>>,
    ) -> PyResult<PyBrowser> {
        let http = reader_options.map(http_options).transpose()?.unwrap_or_default();
        let inner = py.detach(|| gulfo_browse::Browser::from_analysis(text, json_doc, base, library.as_deref(), id, http)).py()?;
        Ok(PyBrowser { inner })
    }

    #[getter]
    fn kind(&self) -> &'static str {
        self.inner.kind()
    }

    #[getter]
    fn title(&self) -> String {
        self.inner.title()
    }

    #[getter]
    fn location(&self) -> std::ffi::OsString {
        self.inner.location.clone().into_os_string()
    }

    #[getter]
    fn library(&self) -> Option<std::ffi::OsString> {
        self.inner.library().map(|p| p.as_os_str().to_owned())
    }

    #[getter]
    fn served(&self) -> bool {
        self.inner.served()
    }

    /// The datasets the session offers, as JSON (`gulfo_browse::Browser::datasets`).
    fn datasets(&self) -> String {
        self.inner.datasets().to_string()
    }

    fn state(&self, py: Python<'_>, request: &str) -> PyResult<String> {
        let req = parse_json(request, "request")?;
        Ok(py.detach(|| self.inner.state(&req)).py()?.to_string())
    }

    /// Read what `read` (JSON, from `state`) selects at the cross product of `spatial`
    /// positions and `level`.
    #[pyo3(signature = (read, spatial, level, prefer="exact"))]
    fn read<'py>(
        &self,
        py: Python<'py>,
        read: &str,
        spatial: Vec<PyReadonlyArray1<'py, i64>>,
        level: usize,
        prefer: &str,
    ) -> PyResult<Bound<'py, PyAny>> {
        let r = parse_json(read, "read")?;
        let idx = positions(spatial)?;
        let p = self::prefer(prefer)?;
        let out = py.detach(|| self.inner.read(&r, idx, level, p)).py()?;
        nd_to_numpy(py, out)
    }

    fn is_exact(&self, read: &str, level: usize, prefer: &str) -> PyResult<bool> {
        self.inner.is_exact(&parse_json(read, "read")?, level, self::prefer(prefer)?).py()
    }

    fn grid(&self, py: Python<'_>, dataset: &str, array: &str) -> PyResult<PyGrid> {
        Ok(PyGrid { inner: py.detach(|| self.inner.grid(dataset, array)).py()? })
    }

    fn level_for(&self, py: Python<'_>, dataset: &str, array: &str, pixel_size: f64, min_pixels: f64) -> PyResult<usize> {
        py.detach(|| self.inner.level_for(dataset, array, pixel_size, min_pixels)).py()
    }

    fn validate_analysis(&self, py: Python<'_>, text: &str, json_doc: bool, base: PathBuf) -> String {
        py.detach(|| self.inner.validate_analysis(text, json_doc, base)).to_string()
    }
}

/// A library dataset opened by id, read through the library's server when it has one
/// (`gulfo_browse::open_dataset`).
#[pyclass(module = "gulfo._gulfo", name = "Dataset", frozen)]
struct PyDataset {
    inner: Arc<gulfo_browse::Target>,
}

impl PyDataset {
    fn schema(&self, name: &str) -> PyResult<gulfo::analysis::plan::Schema> {
        if !self.inner.array_names().iter().any(|n| n == name) {
            return Err(PyKeyError::new_err(format!("no array {name:?}")));
        }
        self.inner.schema(name).py()
    }
}

#[pymethods]
impl PyDataset {
    /// `id`, `title`, `kind`, `location`, `attrs` and whether reads go to a server, as JSON.
    fn info(&self) -> String {
        let t = &self.inner;
        let remote = matches!(t.kind, gulfo_browse::browser::Kind::Remote(_));
        json!({"id": t.id, "title": t.title, "kind": t.kind_name(), "location": t.location.to_string_lossy(),
               "attrs": t.as_dataset().attrs(), "remote": remote})
        .to_string()
    }

    fn array_names(&self) -> Vec<String> {
        self.inner.array_names()
    }

    fn grid(&self, py: Python<'_>, name: &str) -> PyResult<PyGrid> {
        Ok(PyGrid { inner: py.detach(|| self.schema(name)).map(|s| s.grid)? })
    }

    fn array_meta(&self, py: Python<'_>, name: &str) -> PyResult<String> {
        let s = py.detach(|| self.schema(name))?;
        Ok(json!({
            "dtype": s.dtype.name(),
            "chunks": s.chunks,
            "fill_value": s.fill.map(|f| f.to_json()),
            "levels": s.levels,
            "overview": s.overview,
            "n_entries": s.shape(0)[0],
            "axes": s.axes.iter().map(|x| json!({"name": x.name, "sorted": x.sorted, "attrs": x.attrs})).collect::<Vec<_>>(),
            "attrs": s.attrs,
        })
        .to_string())
    }

    fn axis<'py>(&self, py: Python<'py>, name: &str, axis: &str) -> PyResult<Bound<'py, PyDict>> {
        let s = py.detach(|| self.schema(name))?;
        let x =
            s.axes.iter().find(|x| x.name == axis).ok_or_else(|| PyKeyError::new_err(format!("array {name:?} has no axis {axis:?}")))?;
        column_to_py(py, &x.values)
    }

    fn catalog<'py>(&self, py: Python<'py>, name: &str) -> PyResult<Bound<'py, PyList>> {
        let s = py.detach(|| self.schema(name))?;
        table_to_py(py, &s.catalog)
    }

    /// Read positions of an array at `level`; `prefer` ("exact" or "speed") applies to analyses.
    #[pyo3(signature = (name, idx, level, prefer="exact"))]
    fn read<'py>(
        &self,
        py: Python<'py>,
        name: &str,
        idx: Vec<PyReadonlyArray1<'py, i64>>,
        level: usize,
        prefer: &str,
    ) -> PyResult<Bound<'py, PyAny>> {
        let idx = positions(idx)?;
        let p = self::prefer(prefer)?;
        let out = py.detach(|| self.inner.read(name, &idx, level, p)).py()?;
        nd_to_numpy(py, out)
    }

    fn is_exact(&self, py: Python<'_>, name: &str, level: usize, prefer: &str) -> PyResult<bool> {
        let p = self::prefer(prefer)?;
        py.detach(|| self.inner.is_exact(name, level, p)).py()
    }
}

/// The dataset with `id` in `library` or a child library (`gulfo_browse::open_dataset`).
#[pyfunction]
#[pyo3(signature = (library, id, grids=None))]
fn open_library_dataset(py: Python<'_>, library: PyRef<'_, PyLibrary>, id: &str, grids: Option<PyRef<'_, PyGrids>>) -> PyResult<PyDataset> {
    let lib = library.inner.clone();
    let grids = match grids {
        Some(g) => g.inner.clone(),
        None => Arc::new(gulfo::Grids::new(vec![lib.grid_source()]).with_http(lib.http.clone())),
    };
    let t = py.detach(|| gulfo_browse::open_dataset(&lib, id, &grids)).py()?;
    Ok(PyDataset { inner: Arc::new(t) })
}

/// The grid description `gulfo_browse::grid_info` gives.
#[pyfunction]
fn browse_grid_info(grid: PyRef<'_, PyGrid>) -> String {
    gulfo_browse::grid_info(&grid.inner).to_string()
}

/// Resolve the symbology of array `attrs` (JSON; `gulfo_browse::style::resolve`).
#[pyfunction]
fn resolve_style(attrs: &str) -> PyResult<String> {
    Ok(gulfo_browse::style::resolve(&parse_json(attrs, "attrs")?).to_string())
}

/// Build an analysis from its document text (YAML, or JSON if `json`). Paths in it are
/// relative to `base`; dataset ids are looked up in `library`.
#[pyfunction]
#[pyo3(signature = (text, json_doc, base, params=None, grids=None, library=None))]
fn open_analysis(
    py: Python<'_>,
    text: &str,
    json_doc: bool,
    base: PathBuf,
    params: Option<&str>,
    grids: Option<PyRef<'_, PyGrids>>,
    library: Option<PyRef<'_, PyLibrary>>,
) -> PyResult<PyAnalysis> {
    let params = params_map(params)?;
    let r = gulfo::analysis::plan::Paths::new(base, resolver(grids), library.map(|l| l.inner.clone()));
    let inner = py
        .detach(|| {
            let doc = gulfo::analysis::doc::parse(text, json_doc)?;
            gulfo::analysis::plan::build(doc, &r, &params)
        })
        .py()?;
    Ok(PyAnalysis { inner })
}

fn params_map(params: Option<&str>) -> PyResult<serde_json::Map<String, Value>> {
    match params.map(|p| parse_json(p, "params")).transpose()? {
        None | Some(Value::Null) => Ok(serde_json::Map::new()),
        Some(Value::Object(m)) => Ok(m),
        Some(_) => Err(value_error("params must be a dict")),
    }
}

/// Build the analysis with dataset `id` in `library` (an analysis record): an instance's
/// `for_each` matches, then `params`.
#[pyfunction]
#[pyo3(signature = (library, id, params=None, grids=None))]
fn open_library_analysis(
    py: Python<'_>,
    library: PyRef<'_, PyLibrary>,
    id: &str,
    params: Option<&str>,
    grids: Option<PyRef<'_, PyGrids>>,
) -> PyResult<PyAnalysis> {
    let params = params_map(params)?;
    let lib = library.inner.clone();
    let base = lib.location.parent().map(std::path::Path::to_path_buf).unwrap_or_default();
    let r = gulfo::analysis::plan::Paths::new(base, resolver(grids), Some(lib));
    let inner = py.detach(|| r.analysis_by_id(id, &params)).py()?;
    Ok(PyAnalysis { inner })
}

// --- collections ----------------------------------------------------------------------------

/// A collection of files sharing a grid (SPEC §8), read through its index or its members.
#[pyclass(module = "gulfo._gulfo", name = "Collection")]
struct PyCollection {
    inner: Collection,
}

impl PyCollection {
    fn array(&self, name: &str) -> PyResult<&gulfo::collection::CollectionArray> {
        self.inner.array(name).ok_or_else(|| no_array(name))
    }
}

#[pymethods]
impl PyCollection {
    fn grid_info(&self) -> String {
        grid_info(&self.inner.grid).to_string()
    }

    /// Valid cells of a regular grid at `level` (None: every cell is valid).
    fn grid_mask<'py>(&self, py: Python<'py>, level: usize) -> PyResult<Option<Bound<'py, PyAny>>> {
        grid_mask(py, &self.inner.grid, level)
    }

    /// The cells table of an irregular grid at `level`.
    #[pyo3(signature = (level, columns=None))]
    fn grid_cells<'py>(&self, py: Python<'py>, level: usize, columns: Option<Vec<String>>) -> PyResult<Bound<'py, PyList>> {
        grid_cells_py(py, &self.inner.grid, level, columns)
    }

    fn grid_geometries<'py>(&self, py: Python<'py>, level: usize) -> PyResult<Bound<'py, PyList>> {
        grid_geometries_py(py, &self.inner.grid, level)
    }

    fn grid_parent<'py>(&self, py: Python<'py>, level: usize) -> PyResult<Bound<'py, PyAny>> {
        grid_parent_py(py, &self.inner.grid, level)
    }

    fn array_names(&self) -> Vec<String> {
        self.inner.arrays.iter().map(|a| a.name.clone()).collect()
    }

    fn member_paths(&self) -> Vec<std::ffi::OsString> {
        self.inner.member_paths().into_iter().map(|p| p.as_os_str().to_owned()).collect()
    }

    /// (members open, reads, requests, bytes) summed over the members opened so far.
    fn io_stats(&self) -> (usize, u64, u64, u64) {
        let (n, s) = self.inner.io_stats();
        (n, s.reads, s.requests, s.bytes_read)
    }

    fn array_meta(&self, name: &str) -> PyResult<String> {
        let a = self.array(name)?;
        let g = &self.inner.grid;
        let mut dims = vec!["entry".to_string()];
        dims.extend(a.axes.iter().map(|x| x.name.clone()));
        dims.extend(g.spatial_dims().iter().map(|s| s.to_string()));
        Ok(json!({
            "dtype": a.dtype.name(),
            "dims": dims,
            "fill_value": a.fill_value.to_json(),
            "levels": a.levels,
            "n_entries": a.n_entries(),
            "shapes": (0..=a.levels).map(|l| a.shape(g, l)).collect::<Vec<_>>(),
            "axes": a.axes.iter().map(|x| json!({"name": x.name, "sorted": x.sorted})).collect::<Vec<_>>(),
            "member": a.member,
            "local": a.local,
        })
        .to_string())
    }

    fn axis<'py>(&self, py: Python<'py>, name: &str, axis: &str) -> PyResult<Bound<'py, PyDict>> {
        let a = self.array(name)?;
        let x =
            a.axes.iter().find(|x| x.name == axis).ok_or_else(|| PyKeyError::new_err(format!("array {name:?} has no axis {axis:?}")))?;
        column_to_py(py, &x.values)
    }

    fn catalog<'py>(&self, py: Python<'py>, name: &str) -> PyResult<Bound<'py, PyList>> {
        table_to_py(py, &self.array(name)?.catalog)
    }

    fn read<'py>(&self, py: Python<'py>, name: &str, idx: Vec<PyReadonlyArray1<'py, i64>>, level: usize) -> PyResult<Bound<'py, PyAny>> {
        let idx = positions(idx)?;
        let out = py.detach(|| self.inner.read_positions(name, &idx, level)).py()?;
        nd_to_numpy(py, out)
    }
}

/// Open a collection index (`.gulfoc`); `reader_options` apply to the index and members that
/// are URLs.
#[pyfunction]
#[pyo3(signature = (path, grids=None, reader_options=None, workers=None, max_memory=None))]
fn open_collection(
    py: Python<'_>,
    path: PathBuf,
    grids: Option<PyRef<'_, PyGrids>>,
    reader_options: Option<&Bound<'_, PyDict>>,
    workers: Option<usize>,
    max_memory: Option<u64>,
) -> PyResult<PyCollection> {
    let g = resolver(grids);
    let http = reader_options.map(http_options).transpose()?.unwrap_or_default();
    let opts = gulfo::ReadOptions { http, workers, max_memory };
    Ok(PyCollection { inner: py.detach(|| Collection::open_with(&path, g, opts)).py()? })
}

/// A collection over member files, without an index.
#[pyfunction]
#[pyo3(signature = (paths, grids=None, reader_options=None, workers=None, max_memory=None))]
fn collection_of(
    py: Python<'_>,
    paths: Vec<PathBuf>,
    grids: Option<PyRef<'_, PyGrids>>,
    reader_options: Option<&Bound<'_, PyDict>>,
    workers: Option<usize>,
    max_memory: Option<u64>,
) -> PyResult<PyCollection> {
    let g = resolver(grids);
    let http = reader_options.map(http_options).transpose()?.unwrap_or_default();
    let opts = gulfo::ReadOptions { http, workers, max_memory };
    Ok(PyCollection { inner: py.detach(|| Collection::from_members_with(&paths, g, opts)).py()? })
}

/// Reproducible UUIDs for new files (seed), or random ones again (None).
#[pyfunction]
#[pyo3(signature = (seed=None))]
fn set_uuid_seed(seed: Option<u64>) {
    gulfo::set_uuid_seed(seed);
}

/// Write a collection index for member files; returns its manifest as JSON.
#[pyfunction]
#[pyo3(signature = (path, members, grids=None, attrs=None))]
fn write_collection_index(
    py: Python<'_>,
    path: PathBuf,
    members: Vec<PathBuf>,
    grids: Option<PyRef<'_, PyGrids>>,
    attrs: Option<String>,
) -> PyResult<String> {
    let g = resolver(grids);
    let attrs = attrs.map(|a| serde_json::from_str(&a)).transpose().map_err(|e| PyValueError::new_err(e.to_string()))?;
    Ok(py.detach(|| gulfo::write_collection_index(&path, &members, g, attrs)).py()?.to_string())
}

// --- streams -------------------------------------------------------------------------------

/// A Python binary file object as a `Read`.
struct PyRead(Py<PyAny>);

impl std::io::Read for PyRead {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        Python::attach(|py| {
            let b = self.0.bind(py).call_method1("read", (buf.len(),))?;
            let b = b.cast::<PyBytes>()?.as_bytes();
            let n = b.len().min(buf.len());
            buf[..n].copy_from_slice(&b[..n]);
            Ok(n)
        })
        .map_err(|e: PyErr| std::io::Error::other(e))
    }
}

/// Events of a stream read sequentially from a Python binary file object, as tuples:
/// ("grid", Grid), ("schema", name, meta JSON, [axis columns]), ("catalog", name, start,
/// table), ("chunk" or "slice", name, level, coords, start, array or None), ("end", manifest
/// JSON or None).
#[pyclass(module = "gulfo._gulfo", name = "StreamReader")]
struct PyStreamReader {
    inner: gulfo::StreamReader<PyRead>,
}

#[pymethods]
impl PyStreamReader {
    #[new]
    #[pyo3(signature = (f, grids=None, decode=true))]
    fn new(f: Py<PyAny>, grids: Option<PyRef<'_, PyGrids>>, decode: bool) -> PyStreamReader {
        PyStreamReader { inner: gulfo::StreamReader::new(PyRead(f), resolver(grids), decode) }
    }

    fn __iter__(slf: PyRef<'_, Self>) -> PyRef<'_, Self> {
        slf
    }

    fn __next__<'py>(&mut self, py: Python<'py>) -> PyResult<Option<Bound<'py, PyAny>>> {
        use gulfo::StreamEvent as E;
        let Some(ev) = self.inner.next() else { return Ok(None) };
        let data = |d: Option<NdArray>| d.map(|a| nd_to_numpy(py, a)).transpose();
        Ok(Some(match ev.py()? {
            E::Grid(g) => ("grid", PyGrid { inner: g }).into_pyobject(py)?.into_any(),
            E::Schema { name, meta, axes } => {
                let ax = axes.iter().map(|a| column_to_py(py, &a.values)).collect::<PyResult<Vec<_>>>()?;
                ("schema", name, meta.to_string(), ax).into_pyobject(py)?.into_any()
            }
            E::Catalog { name, start, rows } => ("catalog", name, start, table_to_py(py, &rows)?).into_pyobject(py)?.into_any(),
            E::Chunk { name, level, coords, start, data: d } => {
                ("chunk", name, level, coords, start, data(d)?).into_pyobject(py)?.into_any()
            }
            E::Slice { name, level, coords, start, data: d } => {
                ("slice", name, level, coords, start, data(d)?).into_pyobject(py)?.into_any()
            }
            E::End(m) => ("end", m.map(|m| m.to_string())).into_pyobject(py)?.into_any(),
        }))
    }
}

// --- crosswalks -----------------------------------------------------------------------------

/// A crosswalk between two grids: opened from a file, or derived between regular grids.
#[pyclass(module = "gulfo._gulfo", name = "Crosswalk", frozen)]
struct PyCrosswalk {
    inner: Arc<gulfo::Crosswalk>,
}

#[pymethods]
impl PyCrosswalk {
    #[getter]
    fn kind(&self) -> &'static str {
        self.inner.kind.name()
    }

    #[getter]
    fn source(&self) -> PyGrid {
        PyGrid { inner: self.inner.source.clone() }
    }

    #[getter]
    fn target(&self) -> PyGrid {
        PyGrid { inner: self.inner.target.clone() }
    }

    /// zones: source pixels per target cell (None for other kinds).
    fn pixels<'py>(&self, py: Python<'py>) -> PyResult<Option<Bound<'py, PyAny>>> {
        self.inner.pixels().map(|p| to_numpy(py, p.to_vec(), &[p.len()])).transpose()
    }

    /// overlay: the pairs as cell ids with area and fractions, as a dict of NumPy arrays.
    fn table<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyDict>> {
        let x = self.inner.clone();
        let t = py.detach(|| x.table()).py()?;
        let n = t.area.len();
        let d = PyDict::new(py);
        d.set_item("source_id", to_numpy(py, t.source_id, &[n])?)?;
        d.set_item("target_id", to_numpy(py, t.target_id, &[n])?)?;
        d.set_item("area", to_numpy(py, t.area, &[n])?)?;
        d.set_item("source_fraction", to_numpy(py, t.source_fraction, &[n])?)?;
        d.set_item("target_fraction", to_numpy(py, t.target_fraction, &[n])?)?;
        Ok(d)
    }

    /// Project `values` (a NumPy array of `dtype`) with `method`; see `gulfo::Crosswalk::project`.
    #[pyo3(signature = (values, dtype, method, fill=None, reverse=false))]
    fn project<'py>(
        &self,
        py: Python<'py>,
        values: &Bound<'py, PyAny>,
        dtype: &str,
        method: &str,
        fill: Option<&Bound<'py, PyAny>>,
        reverse: bool,
    ) -> PyResult<Bound<'py, PyAny>> {
        let nd = nd_from_numpy(values, DType::parse(dtype).py()?)?;
        let m = gulfo::ProjectMethod::parse(method).py()?;
        let fill = fill.map(scalar).transpose()?;
        let x = self.inner.clone();
        nd_to_numpy(py, py.detach(|| x.project(&nd, m, fill, reverse)).py()?)
    }
}

/// Open a crosswalk file.
#[pyfunction]
#[pyo3(signature = (path, grids=None, pair_block=None))]
fn open_crosswalk(py: Python<'_>, path: PathBuf, grids: Option<PyRef<'_, PyGrids>>, pair_block: Option<usize>) -> PyResult<PyCrosswalk> {
    let g = resolver(grids);
    let mut x = py.detach(|| gulfo::Crosswalk::open(&path, &g)).py()?;
    x.pair_block = pair_block.unwrap_or(x.pair_block);
    Ok(PyCrosswalk { inner: Arc::new(x) })
}

/// The resample crosswalk between the regular grids of two open files or grids.
/// `pair_block` (both functions) overrides the pairs projected at once, for tests.
#[pyfunction]
#[pyo3(signature = (source, target, check_crs, pair_block=None))]
fn resample(source: &Bound<'_, PyAny>, target: &Bound<'_, PyAny>, check_crs: bool, pair_block: Option<usize>) -> PyResult<PyCrosswalk> {
    let g = |o| grid_of(o)?.ok_or_else(|| value_error("resample takes open Files, Collections or Grids"));
    let mut x = gulfo::Crosswalk::resample(g(source)?, g(target)?, check_crs).py()?;
    x.pair_block = pair_block.unwrap_or(x.pair_block);
    Ok(PyCrosswalk { inner: Arc::new(x) })
}

// --- libraries ------------------------------------------------------------------------------

/// A library read from a `gulfo-library.json` file or URL.
#[pyclass(module = "gulfo._gulfo", name = "Library", frozen)]
struct PyLibrary {
    inner: Arc<gulfo::Library>,
}

#[pymethods]
impl PyLibrary {
    #[getter]
    fn location(&self) -> std::ffi::OsString {
        self.inner.location.clone().into_os_string()
    }

    /// The library as JSON text.
    fn data(&self) -> String {
        self.inner.data.to_string()
    }

    fn href(&self, href: &str) -> PyResult<std::ffi::OsString> {
        Ok(self.inner.href(href).py()?.into_os_string())
    }

    fn child(&self, py: Python<'_>, href: &str) -> PyResult<PyLibrary> {
        let l = self.inner.clone();
        Ok(PyLibrary { inner: py.detach(|| l.open_child(href)).py()? })
    }

    fn grid_href(&self, py: Python<'_>, fingerprint: &str) -> PyResult<Option<std::ffi::OsString>> {
        let l = self.inner.clone();
        Ok(py.detach(|| l.grid_href(fingerprint)).py()?.map(PathBuf::into_os_string))
    }

    /// Stale records as JSON text.
    fn stale(&self, py: Python<'_>) -> String {
        let l = self.inner.clone();
        Value::Array(py.detach(|| l.stale())).to_string()
    }
}

#[pyfunction]
#[pyo3(signature = (location, reader_options=None))]
fn open_library(py: Python<'_>, location: PathBuf, reader_options: Option<&Bound<'_, PyDict>>) -> PyResult<PyLibrary> {
    let http = reader_options.map(http_options).transpose()?.unwrap_or_default();
    Ok(PyLibrary { inner: Arc::new(py.detach(|| gulfo::Library::open_with(&location, &http)).py()?) })
}

fn library_options(
    title: Option<String>,
    description: Option<String>,
    attrs: Option<&str>,
    max_distinct: usize,
    facets: Option<&str>,
    bbox_wgs84: Option<Py<PyAny>>,
) -> PyResult<gulfo::LibraryOptions> {
    let facets = match facets.map(|a| parse_json(a, "facets")).transpose()? {
        None | Some(Value::Null) => None,
        Some(Value::Array(v)) => Some(v),
        Some(_) => return Err(value_error("facets must be a list")),
    };
    let attrs = match attrs.map(|a| parse_json(a, "attrs")).transpose()? {
        None | Some(Value::Null) => None,
        Some(Value::Object(m)) => Some(m),
        Some(_) => return Err(value_error("attrs must be a dict")),
    };
    let bbox_wgs84: Option<gulfo::BboxFn> = bbox_wgs84.map(|f| -> gulfo::BboxFn {
        Arc::new(move |crs: &str, b: [f64; 4]| {
            Python::attach(|py| f.bind(py).call1((crs, b.to_vec())).ok().and_then(|r| r.extract::<Option<[f64; 4]>>().ok().flatten()))
        })
    });
    Ok(gulfo::LibraryOptions { title, description, attrs, max_distinct, facets, bbox_wgs84 })
}

/// Let collection paths and library hrefs lead outside the file's directory (SPEC §6.3).
#[pyfunction]
fn allow_outside_paths(allow: bool) {
    gulfo::remote::allow_outside_paths(allow);
}

/// Whether writers wait for another writer's lock or fail at once (SPEC §6.2).
#[pyfunction]
fn set_lock_wait(wait: bool) {
    gulfo::container::set_lock_wait(wait);
}

/// Set the process-wide reader limits (SPEC §6.3); None keeps a limit as it is. Returns the
/// previous (json_bytes, table_bytes, chunk_bytes).
#[pyfunction]
#[pyo3(signature = (json_bytes=None, table_bytes=None, chunk_bytes=None))]
fn set_limits(json_bytes: Option<usize>, table_bytes: Option<usize>, chunk_bytes: Option<usize>) -> (usize, usize, usize) {
    let old = gulfo::container::limits();
    gulfo::set_limits(gulfo::Limits {
        json_bytes: json_bytes.unwrap_or(old.json_bytes),
        table_bytes: table_bytes.unwrap_or(old.table_bytes),
        chunk_bytes: chunk_bytes.unwrap_or(old.chunk_bytes),
    });
    (old.json_bytes, old.table_bytes, old.chunk_bytes)
}

/// Set the decoded-chunk cache's budget in bytes (0: off); returns the previous budget.
#[pyfunction]
fn set_chunk_cache(nbytes: u64) -> u64 {
    let old = gulfo::cache::chunk_cache();
    gulfo::cache::set_chunk_cache(nbytes);
    old
}

/// The decoded-chunk cache's (capacity, bytes, chunks, hits, misses).
#[pyfunction]
fn chunk_cache_stats() -> (u64, u64, usize, u64, u64) {
    let s = gulfo::cache::chunk_cache_stats();
    (s.capacity, s.bytes, s.chunks, s.hits, s.misses)
}

/// The library record of `root` as JSON text. `bbox_wgs84(crs, bbox)` returns the WGS84 box
/// of a grid record, or None.
#[pyfunction]
#[pyo3(signature = (root, title=None, description=None, attrs=None, max_distinct=64, bbox_wgs84=None, facets=None))]
#[allow(clippy::too_many_arguments)]
fn build_library(
    py: Python<'_>,
    root: PathBuf,
    title: Option<String>,
    description: Option<String>,
    attrs: Option<&str>,
    max_distinct: usize,
    bbox_wgs84: Option<Py<PyAny>>,
    facets: Option<&str>,
) -> PyResult<String> {
    let o = library_options(title, description, attrs, max_distinct, facets, bbox_wgs84)?;
    Ok(py.detach(|| gulfo::build_library(&root, &o)).py()?.to_string())
}

/// Write `root/gulfo-library.json`; returns its path.
#[pyfunction]
#[pyo3(signature = (root, title=None, description=None, attrs=None, max_distinct=64, bbox_wgs84=None, facets=None))]
#[allow(clippy::too_many_arguments)]
fn write_library(
    py: Python<'_>,
    root: PathBuf,
    title: Option<String>,
    description: Option<String>,
    attrs: Option<&str>,
    max_distinct: usize,
    bbox_wgs84: Option<Py<PyAny>>,
    facets: Option<&str>,
) -> PyResult<std::ffi::OsString> {
    let o = library_options(title, description, attrs, max_distinct, facets, bbox_wgs84)?;
    Ok(py.detach(|| gulfo::write_library(&root, &o)).py()?.into_os_string())
}

#[pymodule]
fn _gulfo(m: &Bound<'_, PyModule>) -> PyResult<()> {
    let py = m.py();
    m.add("__version__", env!("CARGO_PKG_VERSION"))?;
    m.add("FormatError", py.get_type::<FormatError>())?;
    m.add("GridNotFound", py.get_type::<GridNotFound>())?;
    m.add("CollectionError", py.get_type::<CollectionError>())?;
    m.add("AnalysisError", py.get_type::<AnalysisError>())?;
    m.add_class::<PyAnalysis>()?;
    m.add_function(wrap_pyfunction!(open_analysis, m)?)?;
    m.add_function(wrap_pyfunction!(open_library_analysis, m)?)?;
    m.add_class::<PyFile>()?;
    m.add_class::<PyCollection>()?;
    m.add_class::<PyGrids>()?;
    m.add_class::<PyGrid>()?;
    m.add_class::<PyStreamReader>()?;
    m.add_function(wrap_pyfunction!(open, m)?)?;
    m.add_function(wrap_pyfunction!(create_regular, m)?)?;
    m.add_function(wrap_pyfunction!(create_irregular, m)?)?;
    m.add_function(wrap_pyfunction!(topology_roundtrip, m)?)?;
    m.add_function(wrap_pyfunction!(create_on_grid, m)?)?;
    m.add_function(wrap_pyfunction!(compact, m)?)?;
    m.add_function(wrap_pyfunction!(_compact_journal_only, m)?)?;
    m.add_function(wrap_pyfunction!(_replay_journal, m)?)?;
    m.add_function(wrap_pyfunction!(_encode, m)?)?;
    m.add_function(wrap_pyfunction!(_encode_best, m)?)?;
    m.add_function(wrap_pyfunction!(_default_pipelines, m)?)?;
    m.add_function(wrap_pyfunction!(_set_pipeline_hints, m)?)?;
    m.add_function(wrap_pyfunction!(_encode_table, m)?)?;
    m.add_function(wrap_pyfunction!(_decode_table, m)?)?;
    m.add_function(wrap_pyfunction!(open_collection, m)?)?;
    m.add_function(wrap_pyfunction!(collection_of, m)?)?;
    m.add_function(wrap_pyfunction!(write_collection_index, m)?)?;
    m.add_function(wrap_pyfunction!(set_uuid_seed, m)?)?;
    m.add_class::<PyCrosswalk>()?;
    m.add_class::<PyLibrary>()?;
    m.add_class::<PyBrowser>()?;
    m.add_class::<PyDataset>()?;
    m.add_function(wrap_pyfunction!(open_library_dataset, m)?)?;
    m.add_function(wrap_pyfunction!(browse_grid_info, m)?)?;
    m.add_function(wrap_pyfunction!(resolve_style, m)?)?;
    m.add_function(wrap_pyfunction!(open_crosswalk, m)?)?;
    m.add_function(wrap_pyfunction!(resample, m)?)?;
    m.add_function(wrap_pyfunction!(open_library, m)?)?;
    m.add_function(wrap_pyfunction!(allow_outside_paths, m)?)?;
    m.add_function(wrap_pyfunction!(set_lock_wait, m)?)?;
    m.add_function(wrap_pyfunction!(set_limits, m)?)?;
    m.add_function(wrap_pyfunction!(set_chunk_cache, m)?)?;
    m.add_function(wrap_pyfunction!(chunk_cache_stats, m)?)?;
    m.add_function(wrap_pyfunction!(build_library, m)?)?;
    m.add_function(wrap_pyfunction!(write_library, m)?)?;
    Ok(())
}
