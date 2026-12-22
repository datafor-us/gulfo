/* Gulfo: C interface to the Gulfo geospatial array format (SPEC.md).
 *
 * Link with libgulfo_c (shared: -lgulfo_c; static: libgulfo_c.a -lpthread -ldl -lm).
 *
 * Conventions
 * - Functions returning int return 0 on success and -1 on error; functions returning
 *   int64_t lengths return -1 on error. After an error, gulfo_last_error gives the message
 *   (kept per thread until the next error).
 * - Strings are NUL-terminated UTF-8. Optional pointer arguments may be NULL.
 * - Definitions are JSON: array specs, catalogs, axis values, attributes, file information.
 * - Data buffers are C order (row-major, last dimension fastest) in native byte order,
 *   with the element type given by a GULFO_* dtype code, which must be the array's.
 *   Dimensions are (entry, *named axes, *spatial), spatial being (y, x) for regular grids
 *   and (cell) for irregular ones. Positions are 0-based.
 * - Functions that copy a string out take buf (may be NULL) and its capacity len (NUL
 *   included); they truncate and NUL-terminate, and return the string's full length
 *   without the NUL, so call once with len 0 to size the buffer.
 * - A gulfo_file is not thread-safe; use each from one thread at a time. A gulfo_analysis
 *   may be read from several threads at once.
 */
#ifndef GULFO_H
#define GULFO_H

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

typedef struct gulfo_file gulfo_file;

/* dtype codes */
#define GULFO_INT8 1
#define GULFO_INT16 2
#define GULFO_INT32 3
#define GULFO_INT64 4
#define GULFO_UINT8 5
#define GULFO_UINT16 6
#define GULFO_UINT32 7
#define GULFO_UINT64 8
#define GULFO_FLOAT32 9
#define GULFO_FLOAT64 10
#define GULFO_BOOL 11 /* one byte per value, 0 or 1 */

/* gulfo_create_on_grid */
#define GULFO_EMBED 0     /* copy the grid into the new file */
#define GULFO_REFERENCE 1 /* reference it by fingerprint (SPEC §1.5) */

/* flags of the create functions */
#define GULFO_STREAM 1    /* write as a stream (SPEC §7) */
#define GULFO_CORE_ONLY 2 /* core codec steps only, never pcodec (SPEC §5) */

/* gulfo_compact */
#define GULFO_MERGE_NONE 0 /* no merging of slices */
#define GULFO_MERGE_ALL 1  /* every chunk with slices: for a complete run */
#define GULFO_MERGE_FULL 2 /* chunks whose slices cover the whole chunk: mid-run */

/* Library version (static string). */
const char *gulfo_version(void);

/* The calling thread's last error message. */
int64_t gulfo_last_error(char *buf, size_t len);

/* --- files ---------------------------------------------------------------------------- */

/* Open for reading (mode "r" or NULL) or appending ("a"). grids says where to find a grid
 * the file references by fingerprint: a grid file, a directory of them, a library
 * (gulfo-library.json), or a JSON array of those; NULL for none. */
int gulfo_open(const char *path, const char *mode, const char *grids, gulfo_file **out);

/* Create a file on a new regular grid of nrows x ncols cells. crs is "AUTHORITY:CODE"
 * (such as "EPSG:32615") or a PROJJSON object as JSON text. transform is the affine
 * [a, b, c, d, e, f] of SPEC §3: x = a*col + b*row + c, y = d*col + e*row + f. mask (row-major, nrows*ncols bytes,
 * nonzero = valid cell) may be NULL. levels is the default overview depth of new arrays
 * (not stored in the file); levels < 0 adds levels until the larger side is at most 256
 * cells. attrs_json is a JSON object or NULL. flags: GULFO_STREAM writes the file as a
 * stream (SPEC §7); GULFO_CORE_ONLY uses core codec steps only, so that readers without
 * pcodec can read the whole file (SPEC §5). */
int gulfo_create_regular(const char *path, const char *crs, const double transform[6], int64_t nrows, int64_t ncols,
                        const uint8_t *mask, int levels, const char *attrs_json, int flags, gulfo_file **out);

/* Create a file on the grid of an existing file (grid_path), embedded (GULFO_EMBED) or
 * referenced (GULFO_REFERENCE). With cells (n_cells level-0 cell ids of an irregular grid,
 * in storage order, and GULFO_REFERENCE), the file covers only those cells and its arrays
 * have no overview levels. flags as for gulfo_create_regular; GULFO_CORE_ONLY can't embed
 * an irregular grid. */
int gulfo_create_on_grid(const char *path, const char *grid_path, int how, const int64_t *cells, int64_t n_cells,
                        const char *attrs_json, int flags, gulfo_file **out);

/* Use core codec steps only (never pcodec) for what this session writes from now on
 * (core_only nonzero), or any steps. */
int gulfo_set_core_only(gulfo_file *f, int core_only);

/* For an append session: compact in place on close (merging full chunks only) when the
 * file exceeds threshold times its live bytes (threshold <= 0: never), or with merge_full
 * nonzero when a chunk written in slices is now full. */
int gulfo_set_compaction(gulfo_file *f, double threshold, int merge_full);

/* Replace the file attributes (a JSON object). */
int gulfo_set_attrs(gulfo_file *f, const char *attrs_json);

/* Commit what has been written so far. */
int gulfo_flush(gulfo_file *f);

/* Flush (when writing), then close and free f, even on error. NULL is a no-op. */
int gulfo_close(gulfo_file *f);

/* Reclaim dead space and merge slices (SPEC §4.2-4.3): in place (dst NULL; readers must not
 * have the file open) or to a new file dst. slack: fraction of live bytes that may stay
 * dead (0.01 is typical). size_before and size_after may be NULL. */
int gulfo_compact(const char *src, const char *dst, double slack, int merge, const char *grids, int64_t *size_before,
                 int64_t *size_after);

/* --- arrays --------------------------------------------------------------------------- */

/* Define an array. spec_json is an object:
 *   "dtype"     "int8" ... "uint64", "float32", "float64", "bool" (required)
 *   "chunks"    chunk size per dimension (required)
 *   "axes"      [{"name": ..., "values": [...], "sorted": true|false|null}, ...] in
 *               dimension order (values: numbers or strings; sorted null: detect); an axis
 *               may add "bounds": {"start": [...], "end": [...]} and "attrs": {...}
 *   "fill_value" number, "NaN", "Infinity", "-Infinity", or null (default: NaN for floats,
 *               none otherwise)
 *   "overview"  "mean", "sum", "min", "max", "mode", "nearest", or null (none)
 *   "overview_levels"   how many of the grid's overview levels to build (default: all)
 *   "overview_decimals" "auto" (default), null (unrounded) or decimal places
 *   "pipelines" candidate codec pipelines (SPEC §2.6; default: chosen from the dtype)
 *   "codec_selection"   "ranked" (default), "smallest" or "first"
 *   "attrs"     a JSON object */
int gulfo_create_array(gulfo_file *f, const char *name, const char *spec_json);

/* Append entries: catalog rows, as {"column": [values], ...} or [["column", [values]], ...]
 * (values: strings, booleans, integers or numbers; null for missing). With data (may be
 * NULL), also write them: shape (rows, *axes, *spatial) of dtype. first_entry (may be
 * NULL) receives the first new entry's position. */
int gulfo_append(gulfo_file *f, const char *name, const char *catalog_json, int dtype, const void *data,
                int64_t *first_entry);

/* Write a region at level 0: data of dtype with ndim (the array's) dimensions of the given
 * shape, starting at entry, at axis_starts (one per named axis, or NULL for zeros) and, for
 * regular grids, at (row0, col0). Irregular grids are written whole (row0 = col0 = 0). */
int gulfo_write(gulfo_file *f, const char *name, int dtype, const void *data, int ndim, const int64_t *shape,
               int64_t entry, const int64_t *axis_starts, int64_t row0, int64_t col0);

/* Append values (a JSON array) to a named axis. */
int gulfo_extend_axis(gulfo_file *f, const char *name, const char *axis, const char *values_json);

/* --- reading -------------------------------------------------------------------------- */

/* The file as JSON: {"grid": {type, crs (a string or PROJJSON object), crs_epoch,
 * fingerprint, levels (overview levels the grid allows), shapes}, "attrs", "arrays":
 * {name: {dtype, dtype_code, dims, levels, shapes (per level), chunks, n_entries,
 * fill_value, overview, axes: [{name, sorted, values[, bounds, attrs]}], attrs}}}. */
int64_t gulfo_info_json(gulfo_file *f, char *buf, size_t len);

/* An array's catalog as JSON: {"rows", "columns": [{"name", "type", "values"}]}. */
int64_t gulfo_catalog_json(gulfo_file *f, const char *name, char *buf, size_t len);

/* Cell ids of the file's irregular grid (or subset of one) at an overview level, in
 * storage order (the order of the cell dimension). Copies up to len ids into ids (may be
 * NULL) and returns how many there are; -1 on error (e.g. a regular grid). */
int64_t gulfo_grid_cells(gulfo_file *f, int level, int64_t *ids, size_t len);

/* An array's dtype code, number of dimensions, overview levels and named axes (each
 * pointer may be NULL). */
int gulfo_array_info(gulfo_file *f, const char *name, int *dtype, int *ndim, int *levels, int *n_axes);

/* An array's shape at an overview level (0: full resolution) into shape[ndim]. */
int gulfo_array_shape(gulfo_file *f, const char *name, int level, int64_t *shape);

/* Read a region at a level into out (C order, dtype): start and count per dimension
 * (start NULL: zeros; count NULL: to the end). Unwritten values read as the fill value. */
int gulfo_read(gulfo_file *f, const char *name, int level, int dtype, const int64_t *start, const int64_t *count,
              void *out);

/* --- analyses (ANALYSIS.md) ------------------------------------------------------------ */

typedef struct gulfo_analysis gulfo_analysis;

/* prefer of the analysis reads (ANALYSIS.md §10) */
#define GULFO_EXACT 0 /* the values materializing would store */
#define GULFO_SPEED 1 /* the analysis on the inputs' overview levels */

/* Build the analysis in a .gulfo-analysis.yaml or .json file. Input hrefs are relative to
 * the file's directory; dataset ids are looked up in the library at library (its
 * gulfo-library.json, or NULL for none). params_json is a JSON object of parameter values,
 * or NULL. grids is as for gulfo_open; NULL uses the library. */
int gulfo_analysis_open(const char *path, const char *library, const char *params_json, const char *grids,
                        gulfo_analysis **out);

/* Build the analysis with dataset id in the library (or one of its child libraries). An
 * analysis from a library uses its fresh materialized result in .gulfo-cache, if any. */
int gulfo_analysis_open_id(const char *library, const char *id, const char *params_json, const char *grids,
                           gulfo_analysis **out);

/* Free a. NULL is a no-op. */
void gulfo_analysis_close(gulfo_analysis *a);

/* The analysis as JSON: {"hash", "id", "title", "description", "attrs", "params", "inputs":
 * [{name, dataset, href}], "materialized" (whether a materialized result serves exact
 * reads), "cache" (its default path, or null), "outputs": {name: {dtype, dtype_code, dims,
 * levels, shapes (per level), chunks, fill_value, overview, exact_from_inputs, grid (its
 * fingerprint), axes: [{name, sorted, values[, attrs]}], attrs}}}. */
int64_t gulfo_analysis_info_json(gulfo_analysis *a, char *buf, size_t len);

/* An output's catalog, as gulfo_catalog_json gives it. */
int64_t gulfo_analysis_catalog_json(gulfo_analysis *a, const char *name, char *buf, size_t len);

/* Cell ids of an output's irregular grid at a level, as gulfo_grid_cells gives them. */
int64_t gulfo_analysis_grid_cells(gulfo_analysis *a, const char *name, int level, int64_t *ids, size_t len);

/* An output's dtype code, number of dimensions, overview levels and named axes (each
 * pointer may be NULL). */
int gulfo_analysis_output_info(gulfo_analysis *a, const char *name, int *dtype, int *ndim, int *levels, int *n_axes);

/* An output's shape at an overview level into shape[ndim]. */
int gulfo_analysis_shape(gulfo_analysis *a, const char *name, int level, int64_t *shape);

/* Evaluate a region of an output at a level into out, as gulfo_read does. prefer is
 * GULFO_EXACT or GULFO_SPEED. Missing values read as the output's fill value. */
int gulfo_analysis_read(gulfo_analysis *a, const char *name, int level, int prefer, int dtype, const int64_t *start,
                        const int64_t *count, void *out);

/* 1 if a read of an output at a level with prefer gives exact values, 0 if not, -1 on
 * error. */
int gulfo_analysis_is_exact(gulfo_analysis *a, const char *name, int level, int prefer);

/* Evaluate every output and write them to a new Gulfo file at path (NULL: the library's
 * cache, for an analysis from a library), which then serves exact reads. The file
 * references the outputs' grid by fingerprint. */
int gulfo_analysis_materialize(gulfo_analysis *a, const char *path);

/* Use the result materialized at path for exact reads if it is fresh: 1 if it is, 0 if not,
 * -1 on error. */
int gulfo_analysis_use_materialized(gulfo_analysis *a, const char *path);

#ifdef __cplusplus
}
#endif

#endif /* GULFO_H */
