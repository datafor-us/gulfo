/* Writes the regular-grid file of tests/abi.rs through the C interface, then reads parts
 * of it back and checks them. Usage: regular <path> [stream] */
#include <math.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#include "gulfo.h"

#define H 300
#define W 200

static void check(int rc, const char *what) {
    if (rc != 0) {
        char msg[1024];
        gulfo_last_error(msg, sizeof msg);
        fprintf(stderr, "%s: %s\n", what, msg);
        exit(1);
    }
}

static float v_value(long e, long y, long r, long c) {
    if (e == 1 && r < 64 && c < 64) return NAN;
    return (float)((e * 7 + y * 13 + r * 31 + c * 17) % 1000) / 10.0f;
}

/* (n, len(ys), h, w) from entry e0, axis positions ys, window (r0, c0) */
static float *v_data(long e0, long n, const long *ys, long ny, long r0, long h, long c0, long w) {
    float *d = malloc(sizeof(float) * n * ny * h * w), *p = d;
    for (long e = e0; e < e0 + n; e++)
        for (long j = 0; j < ny; j++)
            for (long r = r0; r < r0 + h; r++)
                for (long c = c0; c < c0 + w; c++) *p++ = v_value(e, ys[j], r, c);
    return d;
}

static short n_value(long e, long r, long c) { return (r + c) % 5 == 0 ? -1 : (short)((e * 5 + r * 3 + c) % 200); }

int main(int argc, char **argv) {
    if (argc < 2) return 2;
    const char *path = argv[1];
    int stream = argc > 2 && strcmp(argv[2], "stream") == 0;

    uint8_t *mask = malloc(H * W);
    for (long r = 0; r < H; r++)
        for (long c = 0; c < W; c++) mask[r * W + c] = !(r >= 250 && c >= 150) && (r * 3 + c) % 11 != 0;
    double t[6] = {10, 0, 0, 0, -10, 3000};
    gulfo_file *f;
    check(gulfo_create_regular(path, "EPSG:32615", t, H, W, mask, -1, "{\"title\": \"t\"}", stream, &f), "create");
    check(gulfo_create_array(f, "v",
                            "{\"dtype\": \"float32\", \"chunks\": [1, 2, 64, 64], \"overview\": \"mean\","
                            " \"axes\": [{\"name\": \"year\", \"values\": [2020, 2030, 2040]}]}"),
          "create v");
    check(gulfo_create_array(f, "n", "{\"dtype\": \"int16\", \"chunks\": [2, 128, 128], \"fill_value\": -1, \"overview\": \"max\"}"),
          "create n");

    long y3[3] = {0, 1, 2}, y1[1] = {1}, ylast[1] = {3};
    float *d = v_data(0, 2, y3, 3, 0, H, 0, W);
    int64_t first = -1;
    check(gulfo_append(f, "v", "[[\"scenario\", [\"a\", \"b\"]], [\"n\", [1, 2]]]", GULFO_FLOAT32, d, &first), "append v");
    free(d);
    if (first != 0) return 3;

    short *nd = malloc(sizeof(short) * 3 * H * W), *p = nd;
    for (long e = 0; e < 3; e++)
        for (long r = 0; r < H; r++)
            for (long c = 0; c < W; c++) *p++ = n_value(e, r, c);
    check(gulfo_append(f, "n", "{\"id\": [1, 2, 3]}", GULFO_INT16, nd, NULL), "append n");
    free(nd);
    /* a JSON object's columns are matched to the catalog's order */
    check(gulfo_append(f, "v", "{\"scenario\": [\"c\"], \"n\": [3]}", GULFO_FLOAT32, NULL, &first), "append v, no data");
    if (first != 2) return 3;

    int64_t s1[4] = {1, 3, 40, 50};
    d = v_data(2, 1, y3, 3, 100, 40, 30, 50);
    check(gulfo_write(f, "v", GULFO_FLOAT32, d, 4, s1, 2, NULL, 100, 30), "write window");
    free(d);
    int64_t s2[4] = {1, 1, 10, 10}, a1[1] = {1};
    d = v_data(2, 1, y1, 1, 5, 10, 5, 10);
    check(gulfo_write(f, "v", GULFO_FLOAT32, d, 4, s2, 2, a1, 5, 5), "write slice");
    free(d);
    check(gulfo_extend_axis(f, "v", "year", "[2050]"), "extend axis");
    int64_t s3[4] = {1, 1, H, W}, a3[1] = {3};
    d = v_data(0, 1, ylast, 1, 0, H, 0, W);
    check(gulfo_write(f, "v", GULFO_FLOAT32, d, 4, s3, 0, a3, 0, 0), "write new year");
    free(d);
    /* a wrong dtype is an error, not a crash */
    if (gulfo_write(f, "v", GULFO_FLOAT64, t, 4, s3, 0, a3, 0, 0) == 0) return 4;
    check(gulfo_close(f), "close");

    /* read back */
    check(gulfo_open(path, "r", NULL, &f), "open");
    int dtype, ndim, levels, n_axes;
    check(gulfo_array_info(f, "v", &dtype, &ndim, &levels, &n_axes), "info");
    if (dtype != GULFO_FLOAT32 || ndim != 4 || levels != 1 || n_axes != 1) return 5;
    int64_t shape[4];
    check(gulfo_array_shape(f, "v", 0, shape), "shape");
    if (shape[0] != 3 || shape[1] != 4 || shape[2] != H || shape[3] != W) return 6;
    int64_t st[4] = {0, 0, 0, 0}, ct[4] = {3, 4, H, W};
    float *all = malloc(sizeof(float) * 3 * 4 * H * W);
    check(gulfo_read(f, "v", 0, GULFO_FLOAT32, st, ct, all), "read");
    long bad = 0;
    for (long e = 0; e < 3; e++)
        for (long y = 0; y < 4; y++)
            for (long r = 0; r < H; r++)
                for (long c = 0; c < W; c++) {
                    float got = all[((e * 4 + y) * H + r) * W + c];
                    int written = (e < 2 && y < 3) || (e == 0 && y == 3) ||
                                  (e == 2 && r >= 100 && r < 140 && c >= 30 && c < 80 && y < 3) ||
                                  (e == 2 && y == 1 && r >= 5 && r < 15 && c >= 5 && c < 15);
                    float want = written && mask[r * W + c] ? v_value(e, y, r, c) : NAN;
                    if (!(got == want || (isnan(got) && isnan(want)))) bad++;
                }
    if (bad) {
        fprintf(stderr, "%ld values differ\n", bad);
        return 7;
    }
    int64_t st2[3] = {1, 10, 20}, ct2[3] = {2, 3, 4};
    short reg[24];
    check(gulfo_read(f, "n", 0, GULFO_INT16, st2, ct2, reg), "read region");
    for (long e = 0; e < 2; e++)
        for (long r = 0; r < 3; r++)
            for (long c = 0; c < 4; c++) {
                long R = 10 + r, C = 20 + c;
                short want = mask[R * W + C] ? n_value(1 + e, R, C) : -1;
                if (reg[(e * 3 + r) * 4 + c] != want) return 8;
            }
    char cat[256];
    int64_t n = gulfo_catalog_json(f, "v", cat, sizeof cat);
    if (n < 0 || n >= (int64_t)sizeof cat || !strstr(cat, "\"scenario\"")) return 9;
    n = gulfo_info_json(f, NULL, 0);
    char *info = malloc(n + 1);
    gulfo_info_json(f, info, n + 1);
    if (!strstr(info, "\"fingerprint\"")) return 10;
    free(info);
    check(gulfo_close(f), "close reader");
    free(all);
    free(mask);
    printf("ok\n");
    return 0;
}
