//! Parquet: a part's rows, and GeoParquet when they hold the cells' outlines.

use std::collections::HashMap;
use std::fs::File;
use std::io::BufWriter;
use std::path::Path;
use std::sync::{Arc, Mutex};

use arrow_array::types::*;
use arrow_array::{Array, ArrayRef, ArrowPrimitiveType, BinaryArray, BooleanArray, NullArray, PrimitiveArray, StringArray};
use arrow_buffer::{BooleanBuffer, NullBuffer, ScalarBuffer};
use arrow_schema::{DataType, Field, Schema};
use gulfo::data::Data;
use gulfo::table::{ColType, Column, Values};
use gulfo_render::{Cells, Crs};
use parquet::arrow::ArrowWriter;
use parquet::arrow::arrow_writer::{ArrowColumnWriter, compute_leaves};
use parquet::basic::{Compression, ZstdLevel};
use parquet::file::metadata::KeyValue;
use parquet::file::properties::WriterProperties;
use parquet::file::writer::SerializedFileWriter;
use serde_json::{Map, Value, json};

use super::download::Part;
use super::parallel::each;
use super::params::Params;
use super::rows::{Label, Labels, Rows, Shown, Table};
use crate::{ApiError, ApiResult, Snapshot};

/// Rows a column is made of at a time.
const BATCH: usize = 1 << 16;
/// Rows in a row group.
const GROUP: usize = 1 << 20;

fn failed(e: impl std::error::Error + 'static) -> ApiError {
    if let Some(e) = e.source().and_then(|e| e.downcast_ref::<std::io::Error>()) {
        return gulfo::Error::from(std::io::Error::new(e.kind(), e.to_string())).into();
    }
    ApiError::new(axum::http::StatusCode::INTERNAL_SERVER_ERROR, "internal", format!("writing Parquet: {e}"))
}

/// The outlines of the cells of a part, by place in the grid's level.
struct Outlines {
    cells: Arc<Cells>,
    at: Vec<usize>,
}

pub fn write(s: &Snapshot, part: &Part, p: &Params, path: &Path) -> ApiResult<()> {
    let v = &part.view;
    let mut t = Table::new(s, part, p)?;
    // by default, cells that are on one row each have their outline there
    let asked = match p.get("columns") {
        Some(_) => Some(t.shown.contains(&Shown::Outline)),
        None => p.get("geometry").map(|_| p.flag("geometry")),
    };
    let outlines = match v.cells() {
        Some((_, only)) if asked.unwrap_or(t.count == part.spatial[0].len() && v.crs.known()) => {
            let at = part.spatial[0].iter().map(|&i| only.map_or(i, |o| o[i])).collect();
            Some(Outlines { cells: s.cells(v, part.level, &Crs::lon_lat())?, at })
        }
        None if asked == Some(true) => {
            return Err(ApiError::bad("the cells of a regular grid come as rows with x and y, without outlines: leave out geometry"));
        }
        _ => None,
    };
    if outlines.is_some() && p.get("columns").is_none() {
        t.shown.push(Shown::Outline);
    }
    let t = t;
    // a table repeats its few labels many times: read their text once
    let texts: Vec<Option<Vec<Option<String>>>> = t.labels.iter().map(texts).collect();
    let label = |k: usize, rows: &[usize]| -> ApiResult<ArrayRef> {
        let l = &t.labels[k];
        match &texts[k] {
            Some(x) => Ok(Arc::new(StringArray::from_iter(rows.iter().map(|&i| x[l.at(i)].as_deref())))),
            None => column(&l.take(rows)),
        }
    };
    let value = |r: &Rows, c: usize, rows: &[usize]| {
        let at: Vec<Option<usize>> = rows.iter().map(|&i| r.value(i, c)).collect();
        let valid = at.iter().map(Option::is_some).collect();
        primitive(&r.data.take(&at.iter().map(|i| i.unwrap_or(0)).collect::<Vec<_>>()), Some(valid))
    };
    let make = |r: &Rows, k: usize, rows: &[usize]| -> ApiResult<ArrayRef> {
        match (t.shown[k], &outlines) {
            (Shown::Label(l), _) => label(l, rows),
            (Shown::Value(c), _) => Ok(value(r, c, rows)),
            (Shown::Outline, Some(o)) => Ok(Arc::new(BinaryArray::from_iter(rows.iter().map(|&i| wkb(&o.cells, o.at[i % o.at.len()]))))),
            (Shown::Outline, None) => Err(ApiError::bad("the cells have no outlines")),
        }
    };

    let mut fields = vec![];
    let mut add = |name: &str, ty: &DataType, attrs: &Map<String, Value>| {
        let meta: HashMap<String, String> =
            ["units", "description"].iter().filter_map(|k| Some((k.to_string(), attrs.get(*k)?.as_str()?.to_string()))).collect();
        fields.push(Field::new(name, ty.clone(), true).with_metadata(meta));
    };
    let none = Map::new();
    let ty = primitive(&Data::from_scalars(t.dtype(v.schema.dtype), &[]), None).data_type().clone();
    let mut attrs = v.schema.attrs.as_object().cloned().unwrap_or_default();
    if let Some(d) = &t.display {
        attrs.insert("units".into(), d.units.clone().into());
    }
    for c in &t.shown {
        match *c {
            Shown::Label(k) => {
                let attrs = match &t.labels[k].values {
                    Labels::Column(c) => &c.attrs,
                    Labels::Plane { .. } => &none,
                };
                add(&t.labels[k].name, label(k, &[])?.data_type(), attrs);
            }
            Shown::Value(i) => add(&t.names[i], &ty, &attrs),
            Shown::Outline => add("geometry", &DataType::Binary, &none),
        }
    }
    let schema = Arc::new(Schema::new(fields));

    let mut props = WriterProperties::builder().set_compression(Compression::ZSTD(ZstdLevel::try_new(3).expect("a level")));
    if let Some(o) = &outlines {
        props = props.set_key_value_metadata(Some(vec![KeyValue::new("geo".into(), geo(o).to_string())]));
    }
    let file = BufWriter::new(File::create(path).map_err(gulfo::Error::from)?);
    let w = ArrowWriter::try_new(file, schema.clone(), Some(props.build())).map_err(failed)?;
    let (mut w, factory) = w.into_serialized_writer().map_err(failed)?;
    // the columns of the row group being written, and the rows it has
    let mut group: Option<(Vec<Mutex<Option<ArrowColumnWriter>>>, usize)> = None;
    let mut groups = 0;
    for block in &t.blocks {
        let r = t.read(s, part, block)?;
        let rows: Vec<usize> = (r.first..r.first + r.count).filter(|&i| r.given(i)).collect();
        let mut rest = &rows[..];
        while !rest.is_empty() {
            let (columns, has) = match &mut group {
                Some(g) => g,
                None => {
                    let columns = factory.create_column_writers(groups).map_err(failed)?;
                    groups += 1;
                    group.insert((columns.into_iter().map(|c| Mutex::new(Some(c))).collect(), 0))
                }
            };
            let (now, later) = rest.split_at(rest.len().min(GROUP - *has));
            each(columns.len(), |k| {
                let mut c = columns[k].lock().unwrap();
                let c = c.as_mut().expect("it's open");
                for rows in now.chunks(BATCH) {
                    s.timed()?;
                    for leaf in compute_leaves(schema.field(k), &make(&r, k, rows)?).map_err(failed)? {
                        c.write(&leaf).map_err(failed)?;
                    }
                }
                Ok(())
            })?;
            *has += now.len();
            rest = later;
            if *has == GROUP {
                finish(&mut w, group.take().expect("it's open").0)?;
            }
        }
    }
    if let Some((columns, _)) = group {
        finish(&mut w, columns)?;
    }
    let file = w.into_inner().map_err(failed)?;
    file.into_inner().map_err(|e| gulfo::Error::from(e.into_error()))?;
    Ok(())
}

/// Write a row group's columns to the file.
fn finish(w: &mut SerializedFileWriter<BufWriter<File>>, columns: Vec<Mutex<Option<ArrowColumnWriter>>>) -> ApiResult<()> {
    let done = each(columns.len(), |k| columns[k].lock().unwrap().take().expect("it's open").close().map_err(failed))?;
    let mut g = w.next_row_group().map_err(failed)?;
    for c in done {
        c.append_to_row_group(&mut g).map_err(failed)?;
    }
    g.close().map_err(failed)?;
    Ok(())
}

/// A label's values, if they're text.
fn texts(l: &Label) -> Option<Vec<Option<String>>> {
    let Labels::Column(c) = &l.values else { return None };
    let t = matches!(c.ty, ColType::String).then(|| c.values.as_strings())??;
    Some(t.into_iter().enumerate().map(|(i, t)| c.is_valid(i).then_some(t)).collect())
}

/// GeoParquet's description of the outlines (version 1.1.0), which are in its default CRS.
fn geo(o: &Outlines) -> Value {
    let mut column = json!({"encoding": "WKB", "geometry_types": ["Polygon", "MultiPolygon"]});
    if let Some(b) = o.cells.bounds(Some(&o.at)) {
        column["bbox"] = json!(b);
    }
    json!({"version": "1.1.0", "primary_column": "geometry", "columns": {"geometry": column}})
}

/// A cell's outline as WKB; None without one.
fn wkb(cells: &Cells, cell: usize) -> Option<Vec<u8>> {
    let mut parts: Vec<Vec<&[[f64; 2]]>> = vec![];
    for (outer, ring) in cells.rings(cell) {
        match parts.last_mut() {
            Some(p) if !outer => p.push(ring),
            _ => parts.push(vec![ring]),
        }
    }
    let mut out = vec![];
    let head = |out: &mut Vec<u8>, kind: u32, n: usize| {
        out.push(1);
        out.extend(kind.to_le_bytes());
        out.extend((n as u32).to_le_bytes());
    };
    match parts.len() {
        0 => return None,
        1 => {}
        n => head(&mut out, 6, n),
    }
    for p in parts {
        head(&mut out, 3, p.len());
        for ring in p {
            let close = (ring.first() != ring.last()).then(|| ring[0]);
            out.extend(((ring.len() + usize::from(close.is_some())) as u32).to_le_bytes());
            ring.iter().chain(&close).flatten().for_each(|x| out.extend(x.to_le_bytes()));
        }
    }
    Some(out)
}

fn typed<T: ArrowPrimitiveType>(v: &[T::Native], valid: Option<Vec<bool>>) -> PrimitiveArray<T> {
    PrimitiveArray::new(ScalarBuffer::from(v.to_vec()), valid.map(NullBuffer::from))
}

fn primitive(d: &Data, valid: Option<Vec<bool>>) -> ArrayRef {
    match d {
        Data::Bool(v) => Arc::new(BooleanArray::new(BooleanBuffer::from_iter(v.iter().map(|&b| b != 0)), valid.map(NullBuffer::from))),
        Data::Int8(v) => Arc::new(typed::<Int8Type>(v, valid)),
        Data::Int16(v) => Arc::new(typed::<Int16Type>(v, valid)),
        Data::Int32(v) => Arc::new(typed::<Int32Type>(v, valid)),
        Data::Int64(v) => Arc::new(typed::<Int64Type>(v, valid)),
        Data::UInt8(v) => Arc::new(typed::<UInt8Type>(v, valid)),
        Data::UInt16(v) => Arc::new(typed::<UInt16Type>(v, valid)),
        Data::UInt32(v) => Arc::new(typed::<UInt32Type>(v, valid)),
        Data::UInt64(v) => Arc::new(typed::<UInt64Type>(v, valid)),
        Data::Float32(v) => Arc::new(typed::<Float32Type>(v, valid)),
        Data::Float64(v) => Arc::new(typed::<Float64Type>(v, valid)),
    }
}

/// A column in its Arrow type.
fn column(c: &Column) -> ApiResult<ArrayRef> {
    let valid = || c.validity.clone();
    let a = match (&c.ty, &c.values) {
        (ColType::Prim(_), Values::Prim(d)) => primitive(d, valid()),
        (ColType::Date32, Values::Prim(d)) => {
            Arc::new(arrow_array::cast::AsArray::as_primitive::<Int32Type>(&primitive(d, valid())).reinterpret_cast::<Date32Type>())
        }
        (ColType::Timestamp(u) | ColType::Duration(u), Values::Prim(d)) => {
            let a = primitive(d, valid());
            let a = arrow_array::cast::AsArray::as_primitive::<Int64Type>(&a);
            let unit = match u.as_str() {
                "s" => arrow_schema::TimeUnit::Second,
                "ms" => arrow_schema::TimeUnit::Millisecond,
                "us" => arrow_schema::TimeUnit::Microsecond,
                _ => arrow_schema::TimeUnit::Nanosecond,
            };
            let ty = match &c.ty {
                ColType::Duration(_) => DataType::Duration(unit),
                _ => DataType::Timestamp(unit, c.tz.as_deref().map(Into::into)),
            };
            arrow_array::make_array(a.to_data().into_builder().data_type(ty).build().map_err(failed)?)
        }
        (ColType::String, Values::Bytes { .. }) => {
            let t = c.values.as_strings().unwrap_or_default();
            Arc::new(StringArray::from_iter(t.into_iter().enumerate().map(|(i, t)| c.is_valid(i).then_some(t))))
        }
        (_, Values::Bytes { lens, data }) => {
            let o = Values::offsets(lens);
            Arc::new(BinaryArray::from_iter((0..lens.len()).map(|i| c.is_valid(i).then(|| &data[o[i]..o[i + 1]]))))
        }
        _ => Arc::new(NullArray::new(c.len())),
    };
    Ok(a)
}
