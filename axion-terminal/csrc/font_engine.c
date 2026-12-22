#include <stdint.h>
#include <limits.h>
#include <stdbool.h>
#include <stdlib.h>
#include <string.h>
#include <stdio.h>
#include <pthread.h>

#include <ft2build.h>
#include FT_FREETYPE_H
#include FT_GLYPH_H
#include FT_BITMAP_H

#include <hb.h>
#include <hb-ft.h>

#include <fontconfig/fontconfig.h>

typedef struct {
    int width;
    int height;
    int bearing_x;
    int bearing_y;
    int advance_x;
    int pitch;
    int is_color;   /* 0 = R8 alpha, 1 = BGRA32 */
    int coverage_bits; /* packed MSB-first alpha. Ignored for color. */
    const uint8_t *pixels; /* allocation base, even for negative pitch */
} AxGlyphBitmap;

typedef struct {
    uint32_t gid;
    int32_t xoff, yoff, xadv;
} AxShapedGlyph;

typedef struct {
    int cell_w;
    int cell_h;
    int ascent;
    int descent;
    int underline_pos;
    int underline_thickness;
} AxFontMetrics;

typedef struct {
    FT_Face face;
    hb_font_t *hb_font;
    int is_color_bitmap;
    int style_mask; /* 0=regular, 1=bold, 2=italic, 3=bold_italic, -1=fallback */
} AxFaceEntry;

#define MAX_FACES 32

typedef struct {
    FT_Library ft_lib;
    AxFaceEntry faces[MAX_FACES];
    int num_faces;
    int style_face_idx[4]; /* indices into faces[] for regular, bold, italic, bold_italic */
    int pixel_size;
    int enable_ligatures;
    hb_buffer_t *hb_buf;
    AxFontMetrics metrics;
    uint8_t *scratch_buf;
    size_t scratch_cap;

    char primary_family[128];
    double point_size;
    double dpi;

    /* Async background Fontconfig fallback set (eliminates both startup stall and 51ms 1st-CJK stall!) */
    pthread_mutex_t fc_mu;
    pthread_t fc_thread;
    int fc_thread_started;
    int fc_ready;
    FcFontSet *fc_fallback_set;
    char resolved_primary_path[1024];
} AxFontEngine;

static int load_face_file(AxFontEngine *eng, const char *path, int face_index, int style_mask) {
    if (!path || path[0] == '\0' || eng->num_faces >= MAX_FACES) return -1;
    FT_Face face = NULL;
    if (FT_New_Face(eng->ft_lib, path, face_index, &face) != 0) {
        return -1;
    }
    int is_color = 0;
    if (FT_HAS_COLOR(face) && face->num_fixed_sizes > 0 && !FT_IS_SCALABLE(face)) {
        int best = 0;
        int best_diff = 1000000;
        for (int i = 0; i < face->num_fixed_sizes; i++) {
            int h = face->available_sizes[i].height;
            int diff = abs(h - eng->pixel_size);
            if (diff < best_diff) {
                best_diff = diff;
                best = i;
            }
        }
        FT_Select_Size(face, best);
        is_color = 1;
    } else {
        FT_Set_Pixel_Sizes(face, 0, (FT_UInt)eng->pixel_size);
        if (FT_HAS_COLOR(face)) is_color = 1;
    }
    int idx = eng->num_faces++;
    eng->faces[idx].face = face;
    eng->faces[idx].hb_font = NULL; /* created lazily on first HarfBuzz call */
    eng->faces[idx].is_color_bitmap = is_color;
    eng->faces[idx].style_mask = style_mask;
    if (style_mask >= 0 && style_mask < 4) {
        eng->style_face_idx[style_mask] = idx;
    }
    return idx;
}

static void compute_metrics(AxFontEngine *eng) {
    if (eng->num_faces <= 0) return;
    FT_Face f = eng->faces[0].face;
    int asc = (int)((f->size->metrics.ascender + 32) >> 6);
    int desc = (int)((-f->size->metrics.descender + 32) >> 6);
    int h = (int)((f->size->metrics.height + 32) >> 6);
    if (h < asc + desc) h = asc + desc;
    if (h <= 0) h = eng->pixel_size + 4;

    int adv = 0;
    FT_UInt gi = FT_Get_Char_Index(f, 'M');
    if (gi != 0 && FT_Load_Glyph(f, gi, FT_LOAD_DEFAULT) == 0) {
        adv = (int)((f->glyph->advance.x + 32) >> 6);
    }
    if (adv <= 0) adv = (int)((f->size->metrics.max_advance + 32) >> 6);
    if (adv <= 0) adv = eng->pixel_size / 2 + 1;

    eng->metrics.cell_w = adv;
    eng->metrics.cell_h = h;
    eng->metrics.ascent = asc;
    eng->metrics.descent = desc;
    eng->metrics.underline_pos = (desc > 2) ? (desc / 2) : 1;
    eng->metrics.underline_thickness = (eng->pixel_size >= 24) ? 2 : 1;
}

static int resolve_via_fc(const char *family, double pt, double dpi, int bold, int italic, char *out_path, size_t out_len, int *out_index) {
    FcInit();
    FcPattern *pat = FcNameParse((const FcChar8 *)family);
    if (!pat) return -1;
    FcPatternAddDouble(pat, FC_SIZE, pt);
    FcPatternAddDouble(pat, FC_DPI, dpi);
    if (bold) FcPatternAddInteger(pat, FC_WEIGHT, FC_WEIGHT_BOLD);
    if (italic) FcPatternAddInteger(pat, FC_SLANT, FC_SLANT_ITALIC);
    FcConfigSubstitute(NULL, pat, FcMatchPattern);
    FcDefaultSubstitute(pat);
    FcResult res;
    FcPattern *match = FcFontMatch(NULL, pat, &res);
    FcPatternDestroy(pat);
    if (!match) return -1;
    FcChar8 *file = NULL;
    int idx = 0;
    int ok = -1;
    if (FcPatternGetString(match, FC_FILE, 0, &file) == FcResultMatch && file) {
        strncpy(out_path, (const char *)file, out_len - 1);
        out_path[out_len - 1] = '\0';
        FcPatternGetInteger(match, FC_INDEX, 0, &idx);
        *out_index = idx;
        ok = 0;
    }
    FcPatternDestroy(match);
    return ok;
}

static void *fc_bg_worker(void *arg) {
    AxFontEngine *eng = (AxFontEngine *)arg;
    /* Snapshot the pair together, without holding the lock during Fontconfig I/O. */
    pthread_mutex_lock(&eng->fc_mu);
    double point_size = eng->point_size, dpi = eng->dpi;
    pthread_mutex_unlock(&eng->fc_mu);
    FcInit();
    FcPattern *pat = FcNameParse((const FcChar8 *)eng->primary_family);
    if (!pat) pat = FcPatternCreate();
    FcFontSet *fs = NULL;
    if (pat) {
        FcPatternAddDouble(pat, FC_SIZE, point_size);
        FcPatternAddDouble(pat, FC_DPI, dpi);
        FcConfigSubstitute(NULL, pat, FcMatchPattern);
        FcDefaultSubstitute(pat);
        FcResult res;
        fs = FcFontSort(NULL, pat, FcTrue, NULL, &res);
        FcPatternDestroy(pat);
    }

    pthread_mutex_lock(&eng->fc_mu);
    eng->fc_fallback_set = fs;
    eng->fc_ready = 1;
    pthread_mutex_unlock(&eng->fc_mu);
    return NULL;
}

static void ensure_fc_fallbacks(AxFontEngine *eng) {
    pthread_mutex_lock(&eng->fc_mu);
    int ready = eng->fc_ready;
    int started = eng->fc_thread_started;
    pthread_mutex_unlock(&eng->fc_mu);
    if (ready) return;

    if (started) {
        pthread_join(eng->fc_thread, NULL);
        eng->fc_thread_started = 0;
        return;
    }
    /* Synchronous fallback only if background worker wasn't spawned */
    fc_bg_worker(eng);
}

void ax_font_start_async_fallbacks(AxFontEngine *eng) {
    if (!eng) return;
    pthread_mutex_lock(&eng->fc_mu);
    int already = eng->fc_ready || eng->fc_thread_started;
    if (!already) {
        eng->fc_thread_started = 1;
        if (pthread_create(&eng->fc_thread, NULL, fc_bg_worker, eng) != 0) {
            eng->fc_thread_started = 0;
        }
    }
    pthread_mutex_unlock(&eng->fc_mu);
}

AxFontEngine *ax_font_create(
    const char *primary_family,
    const char *direct_regular_path,
    const char *direct_bold_path,
    const char *direct_italic_path,
    double point_size,
    double dpi,
    int enable_ligatures,
    int async_fallbacks
) {
    if (!(point_size > 0 && dpi > 0 && point_size * dpi / 72.0 <= 65535)) return NULL;
    AxFontEngine *eng = (AxFontEngine *)calloc(1, sizeof(AxFontEngine));
    if (!eng) return NULL;
    if (FT_Init_FreeType(&eng->ft_lib) != 0) {
        free(eng);
        return NULL;
    }
    if (pthread_mutex_init(&eng->fc_mu, NULL) != 0) {
        FT_Done_FreeType(eng->ft_lib);
        free(eng);
        return NULL;
    }
    for (int i = 0; i < 4; i++) eng->style_face_idx[i] = 0;

    strncpy(eng->primary_family, primary_family ? primary_family : "JetBrains Mono", sizeof(eng->primary_family) - 1);
    eng->point_size = point_size;
    eng->dpi = dpi;
    eng->pixel_size = (int)(point_size * dpi / 72.0 + 0.5);
    if (eng->pixel_size < 6) eng->pixel_size = 6;
    eng->enable_ligatures = enable_ligatures;

    char path_buf[1024];
    int face_idx = 0;
    int loaded_primary = -1;
    if (direct_regular_path && direct_regular_path[0] != '\0') {
        loaded_primary = load_face_file(eng, direct_regular_path, 0, 0);
        if (loaded_primary >= 0) {
            strncpy(eng->resolved_primary_path, direct_regular_path, sizeof(eng->resolved_primary_path) - 1);
        }
    }
    if (loaded_primary < 0) {
        if (resolve_via_fc(eng->primary_family, point_size, dpi, 0, 0, path_buf, sizeof(path_buf), &face_idx) == 0) {
            loaded_primary = load_face_file(eng, path_buf, face_idx, 0);
            if (loaded_primary >= 0) {
                strncpy(eng->resolved_primary_path, path_buf, sizeof(eng->resolved_primary_path) - 1);
            }
        }
    }
    if (loaded_primary < 0) {
        /* Last-resort fallback to any monospace font */
        if (resolve_via_fc("monospace", point_size, dpi, 0, 0, path_buf, sizeof(path_buf), &face_idx) == 0) {
            loaded_primary = load_face_file(eng, path_buf, face_idx, 0);
        }
    }
    if (direct_bold_path && direct_bold_path[0] != '\0') {
        load_face_file(eng, direct_bold_path, 0, 1);
    }
    if (direct_italic_path && direct_italic_path[0] != '\0') {
        load_face_file(eng, direct_italic_path, 0, 2);
    }
    compute_metrics(eng);
    if (async_fallbacks) {
        ax_font_start_async_fallbacks(eng);
    }
    return eng;
}

const char *ax_font_resolved_primary_path(const AxFontEngine *eng) {
    return eng ? eng->resolved_primary_path : "";
}

void ax_font_metrics(const AxFontEngine *eng, AxFontMetrics *out) {
    if (eng && out) *out = eng->metrics;
}

int ax_font_resize(AxFontEngine *eng, double point_size, double dpi) {
    if (!eng || !(point_size > 0 && dpi > 0 && point_size * dpi / 72.0 <= 65535)) return -1;
    pthread_mutex_lock(&eng->fc_mu);
    eng->point_size = point_size;
    eng->dpi = dpi;
    pthread_mutex_unlock(&eng->fc_mu);
    eng->pixel_size = (int)(point_size * dpi / 72.0 + 0.5);
    if (eng->pixel_size < 6) eng->pixel_size = 6;
    for (int i = 0; i < eng->num_faces; i++) {
        FT_Face face = eng->faces[i].face;
        if (eng->faces[i].is_color_bitmap && face->num_fixed_sizes > 0 && !FT_IS_SCALABLE(face)) {
            int best = 0, best_diff = 1000000;
            for (int k = 0; k < face->num_fixed_sizes; k++) {
                int diff = abs(face->available_sizes[k].height - eng->pixel_size);
                if (diff < best_diff) { best_diff = diff; best = k; }
            }
            FT_Select_Size(face, best);
        } else {
            FT_Set_Pixel_Sizes(face, 0, (FT_UInt)eng->pixel_size);
        }
        if (eng->faces[i].hb_font) {
            hb_ft_font_changed(eng->faces[i].hb_font);
        }
    }
    compute_metrics(eng);
    return 0;
}

static int find_face_for_cp(AxFontEngine *eng, uint32_t cp, int style_mask, FT_UInt *out_glyph) {
    /* 1. Try preferred style face first (bold/italic/regular) */
    int pref = (style_mask >= 0 && style_mask < 4) ? eng->style_face_idx[style_mask] : 0;
    if (pref >= 0 && pref < eng->num_faces) {
        FT_UInt gi = FT_Get_Char_Index(eng->faces[pref].face, cp);
        if (gi != 0) {
            *out_glyph = gi;
            return pref;
        }
    }
    /* 2. Try already-loaded faces */
    for (int i = 0; i < eng->num_faces; i++) {
        if (i == pref) continue;
        FT_UInt gi = FT_Get_Char_Index(eng->faces[i].face, cp);
        if (gi != 0) {
            *out_glyph = gi;
            return i;
        }
    }
    /* 3. Look up in Fontconfig fallback set (already warmed asynchronously in background!) */
    ensure_fc_fallbacks(eng);
    if (eng->fc_fallback_set) {
        for (int i = 0; i < eng->fc_fallback_set->nfont && eng->num_faces < MAX_FACES; i++) {
            FcPattern *p = eng->fc_fallback_set->fonts[i];
            FcCharSet *cs = NULL;
            if (FcPatternGetCharSet(p, FC_CHARSET, 0, &cs) == FcResultMatch && cs) {
                if (FcCharSetHasChar(cs, cp)) {
                    FcChar8 *file = NULL;
                    int idx = 0;
                    if (FcPatternGetString(p, FC_FILE, 0, &file) == FcResultMatch && file) {
                        FcPatternGetInteger(p, FC_INDEX, 0, &idx);
                        int loaded = load_face_file(eng, (const char *)file, idx, -1);
                        if (loaded >= 0) {
                            FT_UInt gi = FT_Get_Char_Index(eng->faces[loaded].face, cp);
                            if (gi != 0) {
                                *out_glyph = gi;
                                return loaded;
                            }
                        }
                    }
                }
            }
        }
    }
    *out_glyph = 0;
    return 0;
}

static uint8_t *ensure_scratch(AxFontEngine *eng, size_t need) {
    if (need > eng->scratch_cap) {
        uint8_t *p = (uint8_t *)realloc(eng->scratch_buf, need);
        if (!p) return NULL;
        eng->scratch_buf = p;
        eng->scratch_cap = need;
    }
    return eng->scratch_buf;
}

static int rasterize_glyph_from_face(AxFontEngine *eng, int face_i, FT_UInt gi, int target_cols, AxGlyphBitmap *out) {
    if (face_i < 0 || face_i >= eng->num_faces) return -1;
    FT_Face face = eng->faces[face_i].face;
    FT_Int32 flags = FT_LOAD_RENDER | FT_LOAD_TARGET_LIGHT;
    if (FT_HAS_COLOR(face)) {
        flags |= FT_LOAD_COLOR;
    }
    if (FT_Load_Glyph(face, gi, flags) != 0) {
        return -1;
    }
    FT_GlyphSlot slot = face->glyph;
    FT_Bitmap *bm = &slot->bitmap;

    if (bm->width > INT_MAX || bm->rows > INT_MAX) return -1;
    *out = (AxGlyphBitmap) {
        .width = (int)bm->width, .height = (int)bm->rows,
        .bearing_x = slot->bitmap_left, .bearing_y = slot->bitmap_top,
        .advance_x = (int)((slot->advance.x + 32) >> 6),
        .pitch = bm->pitch, .pixels = bm->buffer
    };
    if (!bm->width || !bm->rows) return 0; /* empty outline */
    switch (bm->pixel_mode) {
    case FT_PIXEL_MODE_MONO:  out->coverage_bits = 1; return 0;
    case FT_PIXEL_MODE_GRAY2: out->coverage_bits = 2; return 0;
    case FT_PIXEL_MODE_GRAY4: out->coverage_bits = 4; return 0;
    case FT_PIXEL_MODE_GRAY:  out->coverage_bits = 8; return 0;
    case FT_PIXEL_MODE_BGRA:  out->is_color = 1; break;
    default: return -1; /* LCD and unknown formats are not byte coverage */
    }

    /* Coverage is unpacked in Rust. Only the BGRA downsampler reads here. */
    size_t stride = bm->pitch < 0 ? -(int64_t)bm->pitch : bm->pitch;
    if (!bm->buffer || bm->width > INT_MAX / 4 || stride < (size_t)bm->width * 4 ||
        stride > PTRDIFF_MAX / bm->rows) return -1;
    int cols = target_cols > 0 ? target_cols : 2;
    if (eng->metrics.cell_w <= 0 || eng->metrics.cell_w > INT_MAX / cols ||
        eng->metrics.cell_h <= 0) return -1;
    int max_w = eng->metrics.cell_w * cols, max_h = eng->metrics.cell_h;
    int sw = (int)bm->width, sh = (int)bm->rows;
    if (sw <= max_w && sh <= max_h) return 0;
    /* Area-box downscale for crisp color emoji */
    double scale = (double)max_h / (double)sh;
    if (sw * scale > max_w) scale = (double)max_w / (double)sw;
    int dw = (int)(sw * scale + 0.5);
    int dh = (int)(sh * scale + 0.5);
    if (dw < 1) dw = 1;
    if (dh < 1) dh = 1;
    uint8_t *dst = ensure_scratch(eng, (size_t)dw * (size_t)dh * 4);
    if (!dst) return -1;
    for (int y = 0; y < dh; y++) {
        int sy0 = (int)(y / scale);
        int sy1 = y + 1 == dh ? sh : (int)((y + 1) / scale);
        if (sy1 <= sy0) sy1 = sy0 + 1;
        if (sy1 > sh) sy1 = sh;
        for (int x = 0; x < dw; x++) {
            int sx0 = (int)(x / scale);
            int sx1 = x + 1 == dw ? sw : (int)((x + 1) / scale);
            if (sx1 <= sx0) sx1 = sx0 + 1;
            if (sx1 > sw) sx1 = sw;
            uint64_t acc[4] = {0, 0, 0, 0};
            uint64_t cnt = 0;
            for (int sy = sy0; sy < sy1; sy++) {
                size_t row = bm->pitch < 0 ? sh - 1 - sy : sy;
                const uint8_t *srow = bm->buffer + row * stride;
                for (int sx = sx0; sx < sx1; sx++) {
                    acc[0] += srow[sx * 4 + 0];
                    acc[1] += srow[sx * 4 + 1];
                    acc[2] += srow[sx * 4 + 2];
                    acc[3] += srow[sx * 4 + 3];
                    cnt++;
                }
            }
            uint8_t *dp = dst + ((size_t)y * (size_t)dw + (size_t)x) * 4;
            if (cnt > 0) {
                dp[0] = (uint8_t)(acc[0] / cnt);
                dp[1] = (uint8_t)(acc[1] / cnt);
                dp[2] = (uint8_t)(acc[2] / cnt);
                dp[3] = (uint8_t)(acc[3] / cnt);
            }
        }
    }
    out->width = dw;
    out->height = dh;
    out->bearing_x = (max_w - dw) / 2;
    out->bearing_y = eng->metrics.ascent - (max_h - dh) / 2;
    out->advance_x = max_w;
    out->pitch = dw * 4;
    out->is_color = 1;
    out->pixels = dst;
    return 0;
}

int ax_font_rasterize_cp(AxFontEngine *eng, uint32_t cp, int style_mask, int target_cols, AxGlyphBitmap *out) {
    if (!eng || !out || eng->num_faces == 0) return -1;
    FT_UInt gi = 0;
    int fi = find_face_for_cp(eng, cp, style_mask, &gi);
    return rasterize_glyph_from_face(eng, fi, gi, target_cols, out);
}

/* On-demand HarfBuzz shaping for grapheme clusters (combining marks, ZWJ emoji, etc.) */
int ax_font_shape_cluster(
    AxFontEngine *eng,
    const char *utf8,
    int len,
    uint32_t first_cp,
    int style_mask,
    AxShapedGlyph *out,
    int max_glyphs,
    int *out_face_idx
) {
    if (!eng || eng->num_faces == 0) return -1;
    if (!eng->hb_buf) {
        eng->hb_buf = hb_buffer_create();
    }
    FT_UInt dummy = 0;
    int fi = find_face_for_cp(eng, first_cp, style_mask, &dummy);
    if (!eng->faces[fi].hb_font) {
        eng->faces[fi].hb_font = hb_ft_font_create_referenced(eng->faces[fi].face);
    }
    hb_buffer_clear_contents(eng->hb_buf);
    hb_buffer_add_utf8(eng->hb_buf, utf8, len, 0, len);
    hb_buffer_guess_segment_properties(eng->hb_buf);
    hb_feature_t feats[2];
    unsigned int nfeat = 0;
    if (!eng->enable_ligatures) {
        hb_feature_from_string("-liga", -1, &feats[nfeat++]);
        hb_feature_from_string("-calt", -1, &feats[nfeat++]);
    }
    hb_shape(eng->faces[fi].hb_font, eng->hb_buf, feats, nfeat);
    unsigned int count = 0;
    hb_glyph_info_t *infos = hb_buffer_get_glyph_infos(eng->hb_buf, &count);
    hb_glyph_position_t *pos = hb_buffer_get_glyph_positions(eng->hb_buf, &count);
    if (!hb_buffer_allocation_successful(eng->hb_buf) || !infos || !pos || count > INT_MAX)
        return -1;
    int n = (int)count;
    if (n > max_glyphs) return n; /* ask caller to retry, never return a truncated run */
    for (int i = 0; i < n; i++) {
        out[i].gid = infos[i].codepoint;
        out[i].xoff = ((int64_t)pos[i].x_offset + 32) >> 6;
        out[i].yoff = ((int64_t)pos[i].y_offset + 32) >> 6;
        out[i].xadv = ((int64_t)pos[i].x_advance + 32) >> 6;
    }
    if (out_face_idx) *out_face_idx = fi;
    return n;
}

int ax_font_rasterize_gid(AxFontEngine *eng, int face_idx, uint32_t gid, int target_cols, AxGlyphBitmap *out) {
    return rasterize_glyph_from_face(eng, face_idx, gid, target_cols, out);
}

void ax_font_destroy(AxFontEngine *eng) {
    if (!eng) return;
    if (eng->fc_thread_started) {
        pthread_join(eng->fc_thread, NULL);
        eng->fc_thread_started = 0;
    }
    pthread_mutex_destroy(&eng->fc_mu);
    if (eng->hb_buf) hb_buffer_destroy(eng->hb_buf);
    if (eng->fc_fallback_set) FcFontSetDestroy(eng->fc_fallback_set);
    for (int i = 0; i < eng->num_faces; i++) {
        if (eng->faces[i].hb_font) hb_font_destroy(eng->faces[i].hb_font);
        if (eng->faces[i].face) FT_Done_Face(eng->faces[i].face);
    }
    if (eng->ft_lib) FT_Done_FreeType(eng->ft_lib);
    free(eng->scratch_buf);
    free(eng);
}
