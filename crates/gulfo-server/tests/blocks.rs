//! Downloads read a block at a time and kept on disk: the same as ones read at once, and sent
//! in pieces.
#![cfg(feature = "ows")]

mod library;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use gulfo::data::{DType, Data, NdArray};
use gulfo::overview::Method;
use gulfo::{ArraySpec, File, Grid, GridSource, Grids, NewGrid, RegularGrid};
use gulfo_server::{Config, Server};
use library::{common, get_from, send, start};
use serde_json::json;

const SHAPE: (usize, usize) = (1100, 700);

/// Arrays over several GeoTIFF tiles on a grid at an angle: one with a value for missing cells,
/// one of bytes without.
fn write_big(p: &Path) {
    let mask = (0..SHAPE.0 * SHAPE.1).map(|i| i % 17 != 0).collect();
    let g = RegularGrid::new("EPSG:32615", [8.0, 6.0, 1000.0, 6.0, -8.0, 9000.0], SHAPE, Some(mask), None).unwrap();
    let mut f = File::create(p, NewGrid::Regular(g), json!({"title": "Big"}), false).unwrap();
    let years = common::ints("year", &[2020, 2030]);
    let cells = 4 * SHAPE.0 * SHAPE.1;
    for (name, dtype) in [("f", DType::Float32), ("b", DType::UInt8)] {
        let spec = ArraySpec::new(dtype, &[1, 1, 256, 256]).axis("year", years.clone(), None).overview(Method::Mean);
        f.create_array(name, spec).unwrap();
        let data = match dtype {
            DType::UInt8 => Data::UInt8((0..cells).map(|i| (i * 7 % 251) as u8).collect()),
            _ => Data::Float32((0..cells).map(|i| if i % 13 == 0 { f32::NAN } else { (i % 9973) as f32 / 8.0 }).collect()),
        };
        let data = NdArray::new(vec![2, 2, SHAPE.0, SHAPE.1], data).unwrap();
        f.array_mut(name).unwrap().append(&common::table(vec![common::strings("run", &["r", "s"])]), Some(&data)).unwrap();
    }
    f.close().unwrap();
}

fn data() -> &'static Path {
    static DIR: OnceLock<PathBuf> = OnceLock::new();
    DIR.get_or_init(|| {
        let d = common::scratch("server-blocks");
        common::write_regular(&d.join("reg.gulfo"), false);
        std::fs::copy(common::topo(), d.join("topo.grid.gulfo")).unwrap();
        common::write_irregular(&d.join("irr.gulfo"), "reference");
        common::write_irregular(&d.join("sub.gulfo"), "subset");
        library::write_zones(&d.join("zones.gulfo"));
        write_big(&d.join("big.gulfo"));
        d
    })
}

fn config() -> Config {
    Config::new(data().to_str().unwrap())
}

/// A server that reads as much at once as the downloads here have, and one that reads very
/// little.
fn servers() -> &'static [String; 2] {
    static URLS: OnceLock<[String; 2]> = OnceLock::new();
    URLS.get_or_init(|| [1 << 30, 700].map(|n| start(Config { download_block: n, ..config() })))
}

fn both(path: &str) -> [Vec<u8>; 2] {
    servers().each_ref().map(|s| {
        let (status, body) = get_from(s, path);
        assert_eq!(status, 200, "{path}: {}", String::from_utf8_lossy(&body));
        body
    })
}

#[test]
fn text() {
    for path in [
        "reg/v/data.csv?all=true&bbox=300,900,1400,2300",
        "reg/v/data.csv?all=true&wide=year&bbox=300,900,1400,2300",
        "reg/v/data.ndjson?scenario=c&missing=true&year=*&wide=year",
        "reg/n/data.csv?all=true&overview=1",
        "irr/w/data.csv?all=true",
        "irr/w/data.csv?all=true&wide=k&missing=true",
        "irr/w/data.ndjson?all=true&overview=1",
        "sub/w/data.csv?all=true&attributes=true",
        "zones/w/data.csv?all=true&wide=year&missing=true",
        "zones/w/data.csv?all=true&bbox=9000,9000,9001,9001",
        "reg/v/data.csv?all=true&points=5,5;1995,2995;900,20;905,1500;5,5;-9,5&points-crs=EPSG:32615",
        "reg/v/data.csv?all=true&points=5,5;1995,2995;900,20&points-crs=EPSG:32615&wide=year&missing=true",
        "zones/w/data.csv?all=true&points=105,105;700,1700&points-crs=EPSG:32615",
        "big/f/data.csv?all=true&points=5000,5000;5100,5000;9000,8000;1100,8900&points-crs=EPSG:32615&missing=true",
        "reg/n/data.csv?columns=row,col",
    ] {
        let [a, b] = both(&format!("ows/{path}"));
        assert!(a == b, "{path}: {} and {} bytes", a.len(), b.len());
    }
    // where the cells of a grid at an angle are
    let [a, b] = both("ows/big/f/data.csv?run=s&year=2030&missing=true&bbox=5000,5000,5500,5300");
    assert!(a == b);
    let t = String::from_utf8(a).unwrap();
    assert!(t.lines().count() > 100);
    for l in t.lines().skip(1) {
        let c: Vec<f64> = l.split(',').skip(2).map(|x| x.parse().unwrap_or(f64::NAN)).collect();
        let (row, col) = (c[0] + 0.5, c[1] + 0.5);
        assert_eq!((c[2], c[3]), (8.0 * col + 6.0 * row + 1000.0, 6.0 * col - 8.0 * row + 9000.0));
        let at = c[0] as usize * SHAPE.1 + c[1] as usize;
        let i = 3 * SHAPE.0 * SHAPE.1 + at;
        let given = !i.is_multiple_of(13) && !at.is_multiple_of(17);
        assert_eq!(c[4].to_bits(), if given { (i % 9973) as f64 / 8.0 } else { f64::NAN }.to_bits(), "{l}");
    }
}

/// The directories of a TIFF: what's in each tag, and for where the tiles are, the tiles.
fn directories(b: &[u8]) -> Vec<BTreeMap<u16, Vec<Vec<u8>>>> {
    let short = |i: usize| u16::from_le_bytes(b[i..i + 2].try_into().unwrap());
    let long = |i: usize| u32::from_le_bytes(b[i..i + 4].try_into().unwrap()) as usize;
    let (mut out, mut at) = (vec![], long(4));
    while at != 0 {
        let n = usize::from(short(at));
        let mut tags: BTreeMap<u16, Vec<Vec<u8>>> = (0..n)
            .map(|k| at + 2 + k * 12)
            .map(|e| {
                let len = long(e + 4) * [0, 1, 1, 2, 4, 8, 1, 1, 2, 4, 8, 4, 8][usize::from(short(e + 2))];
                let start = if len > 4 { long(e + 8) } else { e + 8 };
                (short(e), vec![b[start..start + len].to_vec()])
            })
            .collect();
        let longs = |t: &[Vec<u8>]| t[0].chunks(4).map(|x| u32::from_le_bytes(x.try_into().unwrap()) as usize).collect::<Vec<_>>();
        let tiles = longs(&tags[&324]).into_iter().zip(longs(&tags[&325])).map(|(o, n)| b[o..o + n].to_vec()).collect();
        tags.insert(324, tiles);
        out.push(tags);
        at = long(at + 2 + n * 12);
    }
    out
}

#[test]
fn geotiffs() {
    for (path, images, tiles) in [
        ("big/f/data.tif?all=true", 3, 4 * 6),
        ("big/f/data.tif?all=true&compression=deflate", 3, 4 * 6),
        ("big/b/data.tif?all=true", 3, 4 * 6),
        ("big/b/data.tif?run=r&overview=1", 2, 2),
        ("big/f/data.tif?all=true&bbox=5000,5000,9000,8000", 1, 0),
        ("reg/v/data.tif?all=true", 2, 0),
        ("reg/n/data.tif?all=true", 2, 0),
    ] {
        let [a, b] = both(&format!("ows/{path}")).map(|b| directories(&b));
        assert!(a == b, "{path}");
        assert!(a.len() >= images && (tiles == 0 || a[0][&324].len() == tiles), "{path}: {} {}", a.len(), a[0][&324].len());
    }
}

#[test]
fn geotiff_choices() {
    let of = |q: &str| directories(&get_from(&servers()[0], &format!("ows/big/f/data.tif?all=true{q}")).1);
    let (zstd, deflate) = (of(""), of("&compression=deflate"));
    let code = |d: &BTreeMap<u16, Vec<Vec<u8>>>| u16::from_le_bytes(d[&259][0][..2].try_into().unwrap());
    assert!(zstd.iter().all(|d| code(d) == 50000) && deflate.iter().all(|d| code(d) == 8));
    // the same cells, however they're compressed
    for (a, b) in zstd.iter().zip(&deflate) {
        assert_eq!(a[&324].len(), b[&324].len());
        for (a, b) in a[&324].iter().zip(&b[&324]) {
            let mut raw = vec![];
            std::io::Read::read_to_end(&mut flate2::read::ZlibDecoder::new(&b[..]), &mut raw).unwrap();
            assert!(raw.len() == 512 * 512 * 4 && zstd::bulk::decompress(a, raw.len()).unwrap() == raw);
        }
    }
    // the array itself is the same with and without overviews
    let alone = of("&overviews=false");
    assert!(alone.len() == 1 && zstd.len() > 1);
    assert!(alone[0].iter().filter(|(t, _)| **t != 325).eq(zstd[0].iter().filter(|(t, _)| **t != 325)));
    assert_eq!(of("&overviews=true").len(), zstd.len());
}

#[test]
fn gulfo_files() {
    let grids = Grids::new(vec![GridSource::path(common::topo())]);
    let dir = common::scratch("server-blocks-files");
    for (i, (path, array)) in [
        ("reg/v/data.gulfo?all=true", "v"),
        ("reg/v/data.gulfo?all=true&bbox=300,900,1400,2300", "v"),
        ("reg/n/data.gulfo?all=true", "n"),
        ("irr/w/data.gulfo?all=true", "w"),
        ("irr/w/data.gulfo?all=true&k=z,y&run=20", "w"),
        ("sub/w/data.gulfo?all=true", "w"),
        ("big/b/data.gulfo?all=true", "b"),
    ]
    .into_iter()
    .enumerate()
    {
        let mut n = 0;
        let [a, b] = both(&format!("ows/{path}")).map(|b| {
            n += 1;
            let p = dir.join(format!("{i}-{n}.gulfo"));
            std::fs::write(&p, b).unwrap();
            File::open(&p, &grids).unwrap()
        });
        let (a, b) = (&a[array], &b[array]);
        assert!(a.levels == b.levels && a.attrs == b.attrs, "{path}");
        assert_eq!(a.catalog().unwrap().digest().unwrap(), b.catalog().unwrap().digest().unwrap());
        for l in 0..=a.levels {
            let (x, y) = (a.read(l).unwrap(), b.read(l).unwrap());
            assert!(x.shape == y.shape && x.data.to_le_bytes() == y.data.to_le_bytes(), "{path} level {l}");
        }
        assert_eq!(a.coverage().unwrap(), b.coverage().unwrap(), "{path}");
    }
    let _ = std::fs::remove_dir_all(dir);
}

#[cfg(feature = "parquet")]
#[test]
fn parquet() {
    use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;

    for path in [
        "reg/v/data.parquet?all=true&bbox=300,900,1400,2300",
        "irr/w/data.parquet?all=true&geometry=true",
        "irr/w/data.parquet?all=true&wide=k",
        "zones/w/data.parquet?all=true&bbox=9000,9000,9001,9001",
    ] {
        let [a, b] = both(&format!("ows/{path}")).map(|b| {
            let r = ParquetRecordBatchReaderBuilder::try_new(axum::body::Bytes::from(b)).unwrap();
            let schema = r.schema().clone();
            let rows: Vec<_> = r.build().unwrap().map(Result::unwrap).collect();
            // batches end where row groups do, so compare them joined
            (0..schema.fields().len())
                .map(|c| {
                    let parts: Vec<String> = rows
                        .iter()
                        .map(|r| {
                            let a = r.column(c);
                            let f = arrow_array::Array::to_data(a);
                            format!(
                                "{:?}",
                                (0..r.num_rows()).map(|i| format!("{:?}", arrow_array::make_array(f.slice(i, 1)))).collect::<Vec<_>>()
                            )
                        })
                        .collect();
                    parts.concat().replace("][", ", ")
                })
                .collect::<Vec<_>>()
        });
        assert!(a == b, "{path}");
    }
}

fn header<'a>(head: &'a str, name: &str) -> Option<&'a str> {
    head.lines().find_map(|l| l.strip_prefix(name)?.strip_prefix(": "))
}

/// A server that keeps no more than `bytes`, and the directory it has temporary files in.
fn keeping(bytes: u64, name: &str) -> (String, PathBuf) {
    let dir = common::scratch(name);
    (start(Config { download_cache: bytes, temp_dir: Some(dir.clone()), ..config() }), dir)
}

/// The downloads there are in a server's directory.
fn files(dir: &Path) -> usize {
    let own = std::fs::read_dir(dir).unwrap().next().unwrap().unwrap().path();
    std::fs::read_dir(own).unwrap().filter(|f| f.as_ref().unwrap().file_name().to_str().unwrap().starts_with("download-")).count()
}

#[test]
fn pieces_of_one_file() {
    let (s, dir) = keeping(1 << 30, "server-blocks-kept");
    let path = "/ows/reg/v/data.gulfo?scenario=b&year=2030";
    let get = |headers: &str| send(&s, &format!("GET {path}"), headers, "");
    let (head, whole) = get("");
    let tag = header(&head, "etag").unwrap();
    assert!(tag.starts_with('"') && header(&head, "content-length") == Some(&whole.len().to_string()), "{head}");
    // the same file again, and what HEAD says of it
    let (h, again) = get("");
    assert!(header(&h, "etag") == Some(tag) && again == whole, "{h}");
    let (h, none) = send(&s, &format!("HEAD {path}"), "Range: bytes=0-9\r\n", "");
    assert!(h.starts_with("http/1.1 200") && none.is_empty(), "{h}");
    assert_eq!((header(&h, "etag"), header(&h, "content-length")), (Some(tag), header(&head, "content-length")));
    // its pieces, if it's still the same one
    let (h, piece) = get(&format!("Range: bytes=10-99\r\nIf-Range: {tag}\r\n"));
    assert!(h.starts_with("http/1.1 206") && header(&h, "etag") == Some(tag) && piece == whole[10..100], "{h}");
    let (h, all) = get("Range: bytes=10-99\r\nIf-Range: \"another\"\r\n");
    assert!(h.starts_with("http/1.1 200") && all == whole, "{h}");
    let (h, _) = get(&format!("If-None-Match: {tag}\r\n"));
    assert!(h.starts_with("http/1.1 304") && header(&h, "etag").is_some(), "{h}");
    assert_eq!(files(&dir), 1);
    // one that's not to be kept is sent whole
    let (s, dir) = keeping(100, "server-blocks-unkept");
    let (h, all) = send(&s, &format!("GET {path}"), "Range: bytes=10-99\r\n", "");
    assert!(h.starts_with("http/1.1 200") && header(&h, "content-length") == Some(&all.len().to_string()), "{h}");
    assert_eq!(&all[..8], &whole[..8]);
    // and gone once it is
    let gone = (0..100).any(|_| {
        std::thread::sleep(std::time::Duration::from_millis(20));
        files(&dir) == 0
    });
    assert!(gone);
}

#[test]
fn cleans_up_after_itself() {
    let dir = common::scratch("server-blocks-temp");
    let server = Arc::new(Server::new(Config { temp_dir: Some(dir.clone()), ..config() }).unwrap());
    let app = gulfo_server::router(server.clone());
    let rt = tokio::runtime::Runtime::new().unwrap();
    let request = axum::http::Request::get("/ows/reg/v/data.tif").body(axum::body::Body::empty()).unwrap();
    let r = rt.block_on(tower::ServiceExt::oneshot(app, request)).unwrap();
    assert!(r.status().is_success());
    assert_eq!(files(&dir), 1);
    drop((r, server, rt));
    assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn big_values_are_the_source_files() {
    let f = File::open(data().join("big.gulfo"), &Grids::none()).unwrap();
    let Grid::Regular(g) = &*f.grid else { panic!() };
    assert_eq!(g.shape, SHAPE);
    let (_, body) = get_from(&servers()[1], "ows/big/f/data.gulfo?all=true");
    let p = common::scratch("server-blocks-big").join("f.gulfo");
    std::fs::write(&p, body).unwrap();
    let h = File::open(&p, &Grids::none()).unwrap();
    for l in 0..=f["f"].levels {
        assert!(f["f"].read(l).unwrap().data.to_le_bytes() == h["f"].read(l).unwrap().data.to_le_bytes(), "level {l}");
    }
}
