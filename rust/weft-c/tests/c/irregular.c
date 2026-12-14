/* Writes the irregular-grid file of tests/abi.rs through the C interface (on the grid of
 * <grid>, embedded, referenced, or a subset of every third cell), then compacts it to
 * <path>.c.weft. Usage: irregular <path> <grid> embed|reference|subset */
#include <math.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#include "weft.h"

static void check(int rc, const char *what) {
    if (rc != 0) {
        char msg[1024];
        weft_last_error(msg, sizeof msg);
        fprintf(stderr, "%s: %s\n", what, msg);
        exit(1);
    }
}

int main(int argc, char **argv) {
    if (argc < 4) return 2;
    const char *path = argv[1], *grid = argv[2], *how = argv[3];
    int subset = strcmp(how, "subset") == 0;
    weft_file *f;

    int64_t *cells = NULL, n_cells = 0;
    if (subset) {
        check(weft_open(grid, "r", NULL, &f), "open grid");
        int64_t n = weft_grid_cells(f, 0, NULL, 0);
        if (n <= 0) return 3;
        int64_t *ids = malloc(sizeof(int64_t) * n);
        if (weft_grid_cells(f, 0, ids, n) != n) return 3;
        cells = malloc(sizeof(int64_t) * n);
        for (int64_t i = 0; i < n; i += 3) cells[n_cells++] = ids[i];
        free(ids);
        check(weft_close(f), "close grid");
    }
    check(weft_create_on_grid(path, grid, strcmp(how, "embed") == 0 ? WEFT_EMBED : WEFT_REFERENCE, cells, n_cells, NULL, 0, &f),
          "create");
    /* the cells of the new file are those asked for */
    int64_t m = weft_grid_cells(f, 0, NULL, 0);
    if (m <= 0 || (subset && m != n_cells)) return 4;
    if (subset) {
        int64_t *got = malloc(sizeof(int64_t) * m);
        weft_grid_cells(f, 0, got, m);
        if (memcmp(got, cells, sizeof(int64_t) * m) != 0) return 4;
        free(got);
    }
    check(weft_create_array(f, "w",
                            subset ? "{\"dtype\": \"float64\", \"chunks\": [1, 2, 64],"
                                     " \"axes\": [{\"name\": \"k\", \"values\": [\"x\", \"z\", \"y\"]}]}"
                                   : "{\"dtype\": \"float64\", \"chunks\": [1, 2, 64], \"overview\": \"mean\","
                                     " \"axes\": [{\"name\": \"k\", \"values\": [\"x\", \"z\", \"y\"]}]}"),
          "create w");
    double *d = malloc(sizeof(double) * 2 * 3 * m), *p = d;
    for (long e = 0; e < 2; e++)
        for (long j = 0; j < 3; j++)
            for (long i = 0; i < m; i++) *p++ = i % 9 == 0 ? NAN : (double)((e * 11 + j * 7 + i * 13) % 500) / 4.0;
    check(weft_append(f, "w", "{\"run\": [10, 20]}", WEFT_FLOAT64, d, NULL), "append");
    free(d);
    check(weft_close(f), "close");

    char dst[4096];
    snprintf(dst, sizeof dst, "%s.c.weft", path);
    int64_t before = 0, after = 0;
    check(weft_compact(path, dst, 0.01, WEFT_MERGE_ALL, grid, &before, &after), "compact");
    if (before <= 0 || after <= 0) return 5;
    free(cells);
    printf("ok\n");
    return 0;
}
