/* Writes a small file and an analysis on it through the C interface, then evaluates the
 * analysis and checks it: level 0 against the expression, exact overview reads against
 * the materialized result. Usage: analysis <dir> */
#include <math.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#include "gulfo.h"

#define H 37
#define W 45
#define N (2 * H * W)

static void check(int rc, const char *what) {
    if (rc < 0) {
        char msg[1024];
        gulfo_last_error(msg, sizeof msg);
        fprintf(stderr, "%s: %s\n", what, msg);
        exit(1);
    }
}

static void fail(const char *what) {
    fprintf(stderr, "%s\n", what);
    exit(1);
}

static float v_value(long e, long r, long c) {
    if ((r * 7 + c * 3 + e) % 13 == 0) return NAN;
    return (float)((e * 11 + r * 31 + c * 17) % 100) / 8.0f;
}

int main(int argc, char **argv) {
    if (argc < 2) return 2;
    char path[4096], yaml[4096], out[4096];
    snprintf(path, sizeof path, "%s/v.gulfo", argv[1]);
    snprintf(yaml, sizeof yaml, "%s/a.gulfo-analysis.yaml", argv[1]);
    snprintf(out, sizeof out, "%s/a.gulfo", argv[1]);

    double t[6] = {10, 0, 500, 0, -10, 900};
    gulfo_file *f;
    check(gulfo_create_regular(path, "EPSG:32615", t, H, W, NULL, 3, NULL, 0, &f), "create");
    check(gulfo_create_array(f, "v",
                             "{\"dtype\": \"float32\", \"chunks\": [1, 16, 16], \"overview\": \"mean\", "
                             "\"overview_decimals\": null}"),
          "create_array");
    float *v = malloc(sizeof(float) * N);
    for (long e = 0; e < 2; e++)
        for (long r = 0; r < H; r++)
            for (long c = 0; c < W; c++) v[(e * H + r) * W + c] = v_value(e, r, c);
    check(gulfo_append(f, "v", "{\"scenario\": [\"low\", \"high\"]}", GULFO_FLOAT32, v, NULL), "append");
    check(gulfo_close(f), "close");

    FILE *y = fopen(yaml, "w");
    if (!y) fail("write yaml");
    fputs("gulfo_analysis: 1\n"
          "inputs: {v: {href: v.gulfo, array: v}}\n"
          "params: {k: {type: float, default: 1.0}}\n"
          "steps:\n"
          "  - calculate: v * $k + 1\n"
          "outputs:\n"
          "  y: {dtype: float64, overview: mean}\n",
          y);
    fclose(y);

    gulfo_analysis *a;
    check(gulfo_analysis_open(yaml, NULL, "{\"k\": 2.0}", NULL, &a), "analysis_open");
    int64_t n = gulfo_analysis_info_json(a, NULL, 0);
    check((int)n, "info");
    char *info = malloc(n + 1);
    gulfo_analysis_info_json(a, info, n + 1);
    if (!strstr(info, "\"dtype_code\":10") || !strstr(info, "\"k\":2.0")) fail(info);

    double *got = malloc(sizeof(double) * N);
    check(gulfo_analysis_read(a, "y", 0, GULFO_EXACT, GULFO_FLOAT64, NULL, NULL, got), "read level 0");
    for (long i = 0; i < N; i++) {
        double want = (double)v[i] * 2.0 + 1.0;
        if (isnan(want) ? !isnan(got[i]) : got[i] != want) fail("level 0 values");
    }
    /* a window */
    int64_t start[3] = {1, 5, 7}, count[3] = {1, 3, 4};
    double win[12];
    check(gulfo_analysis_read(a, "y", 0, GULFO_SPEED, GULFO_FLOAT64, start, count, win), "read window");
    for (long r = 0; r < 3; r++)
        for (long c = 0; c < 4; c++) {
            double want = got[(1 * H + 5 + r) * W + 7 + c];
            if (isnan(want) ? !isnan(win[r * 4 + c]) : win[r * 4 + c] != want) fail("window values");
        }
    if (gulfo_analysis_read(a, "y", 0, GULFO_EXACT, GULFO_FLOAT32, NULL, NULL, got) == 0) fail("dtype not checked");
    if (gulfo_analysis_read(a, "y", 0, 7, GULFO_FLOAT64, NULL, NULL, got) == 0) fail("prefer not checked");
    check(gulfo_analysis_is_exact(a, "y", 0, GULFO_SPEED), "is_exact");
    if (gulfo_analysis_is_exact(a, "y", 0, GULFO_SPEED) != 1 || gulfo_analysis_is_exact(a, "y", 2, GULFO_SPEED) != 0)
        fail("is_exact");

    /* exact level-2 reads equal the materialized file's */
    double l2[2 * 10 * 12], m2[2 * 10 * 12];
    check(gulfo_analysis_read(a, "y", 2, GULFO_EXACT, GULFO_FLOAT64, NULL, NULL, l2), "read level 2");
    check(gulfo_analysis_materialize(a, out), "materialize");
    if (gulfo_analysis_use_materialized(a, out) != 1) fail("materialized result is not fresh");
    gulfo_file *m;
    check(gulfo_open(out, NULL, path, &m), "open materialized");
    int64_t shape[3];
    check(gulfo_array_shape(m, "y", 2, shape), "shape");
    if (shape[0] != 2 || shape[1] != 10 || shape[2] != 12) fail("level 2 shape");
    check(gulfo_read(m, "y", 2, GULFO_FLOAT64, NULL, NULL, m2), "read materialized");
    for (long i = 0; i < 2 * 10 * 12; i++)
        if (isnan(l2[i]) ? !isnan(m2[i]) : l2[i] != m2[i]) fail("level 2 values");
    check(gulfo_close(m), "close materialized");
    gulfo_analysis_close(a);

    /* another parameter value: the result is stale */
    check(gulfo_analysis_open(yaml, NULL, NULL, NULL, &a), "analysis_open");
    if (gulfo_analysis_use_materialized(a, out) != 0) fail("stale result used");
    gulfo_analysis_close(a);
    free(v);
    free(got);
    free(info);
    puts("ok");
    return 0;
}
