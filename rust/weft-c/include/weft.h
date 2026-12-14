/* weft: C interface to the weft geospatial array format (SPEC.md).
 *
 * Link with libweft_c (shared: -lweft_c; static: libweft_c.a -lpthread -ldl -lm).
 *
 * Conventions
 * - Functions returning int return 0 on success and -1 on error; functions returning
 *   int64_t lengths return -1 on error. After an error, weft_last_error gives the message
 *   (kept per thread until the next error).
 * - Strings are NUL-terminated UTF-8. Optional pointer arguments may be NULL.
 * - Definitions are JSON: array specs, catalogs, axis values, attributes, file information.
 * - Data buffers are C order (row-major, last dimension fastest) in native byte order,
 *   with the element type given by a WEFT_* dtype code, which must be the array's.
 *   Dimensions are (entry, *named axes, *spatial), spatial being (y, x) for regular grids
 *   and (cell) for irregular ones. Positions are 0-based.
 * - Functions that copy a string out take buf (may be NULL) and its capacity len (NUL
 *   included); they truncate and NUL-terminate, and return the string's full length
 *   without the NUL, so call once with len 0 to size the buffer.
 * - A weft_file is not thread-safe; use each from one thread at a time.
 */
#ifndef WEFT_H
#define WEFT_H

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

typedef struct weft_file weft_file;

/* dtype codes */
#define WEFT_INT8 1
#define WEFT_INT16 2
#define WEFT_INT32 3
#define WEFT_INT64 4
#define WEFT_UINT8 5
#define WEFT_UINT16 6
#define WEFT_UINT32 7
#define WEFT_UINT64 8
#define WEFT_FLOAT32 9
#define WEFT_FLOAT64 10
#define WEFT_BOOL 11 /* one byte per value, 0 or 1 */

/* weft_create_on_grid */
#define WEFT_EMBED 0     /* copy the grid into the new file */
#define WEFT_REFERENCE 1 /* reference it by fingerprint (SPEC §1.5) */

/* weft_compact */
#define WEFT_MERGE_NONE 0 /* no merging of slices */
#define WEFT_MERGE_ALL 1  /* every chunk with slices: for a complete run */
#define WEFT_MERGE_FULL 2 /* chunks whose slices cover the whole chunk: mid-run */

/* Library version (static string). */
const char *weft_version(void);

/* The calling thread's last error message. */
int64_t weft_last_error(char *buf, size_t len);

/* --- files ---------------------------------------------------------------------------- */

/* Open for reading (mode "r" or NULL) or appending ("a"). grids says where to find a grid
 * the file references by fingerprint: a grid file, a directory of them, a library
 * (weft-library.json), or a JSON array of those; NULL for none. */
int weft_open(const char *path, const char *mode, const char *grids, weft_file **out);

/* Create a file on a new regular grid of nrows x ncols cells. transform is the affine
 * transform (x0, dx, rx, y0, ry, dy) as in GDAL. mask (row-major, nrows*ncols bytes,
 * nonzero = valid cell) may be NULL. levels < 0 adds overview levels until the larger side
 * is at most 256 cells. attrs_json is a JSON object or NULL. With stream nonzero, the file
 * is written as a stream (SPEC §7). */
int weft_create_regular(const char *path, const char *crs, const double transform[6], int64_t nrows, int64_t ncols,
                        const uint8_t *mask, int levels, const char *attrs_json, int stream, weft_file **out);

/* Create a file on the grid of an existing file (grid_path), embedded (WEFT_EMBED) or
 * referenced (WEFT_REFERENCE). With cells (n_cells level-0 cell ids of an irregular grid,
 * in storage order, and WEFT_REFERENCE), the file covers only those cells and its arrays
 * have no overview levels. */
int weft_create_on_grid(const char *path, const char *grid_path, int how, const int64_t *cells, int64_t n_cells,
                        const char *attrs_json, int stream, weft_file **out);

/* For an append session: compact in place on close (merging full chunks only) when the
 * file exceeds threshold times its live bytes (threshold <= 0: never), or with merge_full
 * nonzero when a chunk written in slices is now full. */
int weft_set_compaction(weft_file *f, double threshold, int merge_full);

/* Replace the file attributes (a JSON object). */
int weft_set_attrs(weft_file *f, const char *attrs_json);

/* Commit what has been written so far. */
int weft_flush(weft_file *f);

/* Flush (when writing), then close and free f, even on error. NULL is a no-op. */
int weft_close(weft_file *f);

/* Reclaim dead space and merge slices (SPEC §4.2-4.3): in place (dst NULL; readers must not
 * have the file open) or to a new file dst. slack: fraction of live bytes that may stay
 * dead (0.01 is typical). size_before and size_after may be NULL. */
int weft_compact(const char *src, const char *dst, double slack, int merge, const char *grids, int64_t *size_before,
                 int64_t *size_after);

/* --- arrays --------------------------------------------------------------------------- */

/* Define an array. spec_json is an object:
 *   "dtype"     "int8" ... "uint64", "float32", "float64", "bool" (required)
 *   "chunks"    chunk size per dimension (required)
 *   "axes"      [{"name": ..., "values": [...], "sorted": true|false|null}, ...] in
 *               dimension order (values: numbers or strings; sorted null: detect)
 *   "fill_value" number, "NaN", "Infinity", "-Infinity", or null (default: NaN for floats,
 *               none otherwise)
 *   "overview"  "mean", "sum", "min", "max", "mode", "nearest", or null (none)
 *   "overview_levels"   how many of the grid's overview levels to build (default: all)
 *   "overview_decimals" "auto" (default), null (unrounded) or decimal places
 *   "pipelines" candidate codec pipelines (SPEC §2.6; default: chosen from the dtype)
 *   "codec_selection"   "ranked" (default), "smallest" or "first"
 *   "attrs"     a JSON object */
int weft_create_array(weft_file *f, const char *name, const char *spec_json);

/* Append entries: catalog rows, as {"column": [values], ...} or [["column", [values]], ...]
 * (values: strings, booleans, integers or numbers; null for missing). With data (may be
 * NULL), also write them: shape (rows, *axes, *spatial) of dtype. first_entry (may be
 * NULL) receives the first new entry's position. */
int weft_append(weft_file *f, const char *name, const char *catalog_json, int dtype, const void *data,
                int64_t *first_entry);

/* Write a region at level 0: data of dtype with ndim (the array's) dimensions of the given
 * shape, starting at entry, at axis_starts (one per named axis, or NULL for zeros) and, for
 * regular grids, at (row0, col0). Irregular grids are written whole (row0 = col0 = 0). */
int weft_write(weft_file *f, const char *name, int dtype, const void *data, int ndim, const int64_t *shape,
               int64_t entry, const int64_t *axis_starts, int64_t row0, int64_t col0);

/* Append values (a JSON array) to a named axis. */
int weft_extend_axis(weft_file *f, const char *name, const char *axis, const char *values_json);

/* --- reading -------------------------------------------------------------------------- */

/* The file as JSON: {"grid": {type, crs, fingerprint, levels, shapes}, "attrs", "arrays":
 * {name: {dtype, dtype_code, dims, levels, shapes (per level), chunks, n_entries,
 * fill_value, overview, axes: [{name, sorted, values}], attrs}}}. */
int64_t weft_info_json(weft_file *f, char *buf, size_t len);

/* An array's catalog as JSON: {"rows", "columns": [{"name", "type", "values"}]}. */
int64_t weft_catalog_json(weft_file *f, const char *name, char *buf, size_t len);

/* Cell ids of the file's irregular grid (or subset of one) at an overview level, in
 * storage order (the order of the cell dimension). Copies up to len ids into ids (may be
 * NULL) and returns how many there are; -1 on error (e.g. a regular grid). */
int64_t weft_grid_cells(weft_file *f, int level, int64_t *ids, size_t len);

/* An array's dtype code, number of dimensions, overview levels and named axes (each
 * pointer may be NULL). */
int weft_array_info(weft_file *f, const char *name, int *dtype, int *ndim, int *levels, int *n_axes);

/* An array's shape at an overview level (0: full resolution) into shape[ndim]. */
int weft_array_shape(weft_file *f, const char *name, int level, int64_t *shape);

/* Read a region at a level into out (C order, dtype): start and count per dimension
 * (start NULL: zeros; count NULL: to the end). Unwritten values read as the fill value. */
int weft_read(weft_file *f, const char *name, int level, int dtype, const int64_t *start, const int64_t *count,
              void *out);

#ifdef __cplusplus
}
#endif

#endif /* WEFT_H */
