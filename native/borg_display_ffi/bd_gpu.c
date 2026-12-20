#define _GNU_SOURCE
#include "borg_display_ffi.h"

#include <EGL/egl.h>
#include <EGL/eglext.h>
#include <GLES2/gl2.h>
#include <GLES2/gl2ext.h>
#include <drm_fourcc.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/sysmacros.h>
#include <unistd.h>

typedef GLenum (GL_APIENTRY *pfn_get_reset_status)(void);

typedef struct bd_dmabuf_fmt {
    uint32_t fourcc;
    uint64_t modifier;
} bd_dmabuf_fmt;

typedef struct bd_tex_entry {
    uint64_t    id;
    GLuint      gl_tex;
    EGLImageKHR egl_image;
} bd_tex_entry;

typedef struct bd_gpu_ctx {
    EGLDisplay dpy;
    EGLContext ctx;
    int        has_robust_context;
    pfn_get_reset_status reset_probe;
    PFNEGLCREATEIMAGEKHRPROC create_image;
    PFNEGLDESTROYIMAGEKHRPROC destroy_image;
    PFNGLEGLIMAGETARGETTEXTURE2DOESPROC image_target_tex2d;

    GLuint prog_tex;
    GLint  u_tex_vp;
    GLint  u_tex_dst;
    GLint  u_tex_uv;
    GLint  u_tex_sampler;
    GLint  u_tex_opaque;

    GLuint prog_solid;
    GLint  u_solid_vp;
    GLint  u_solid_dst;
    GLint  u_solid_color;

    GLuint cur_fbo;
    GLuint cur_fbo_tex;
    int32_t cur_w;
    int32_t cur_h;

    bd_dmabuf_fmt *dmabuf_fmts;
    uint32_t       dmabuf_fmt_count;

    bd_tex_entry *textures;
    size_t        tex_count;
    size_t        tex_cap;
    uint64_t      next_tex_id;
} bd_gpu_ctx;

static int has_ext(const char *exts, const char *needle) {
    if (!exts || !needle) return 0;
    size_t nlen = strlen(needle);
    const char *p = exts;
    while ((p = strstr(p, needle)) != NULL) {
        int left_ok = (p == exts || p[-1] == ' ');
        int right_ok = (p[nlen] == '\0' || p[nlen] == ' ');
        if (left_ok && right_ok) return 1;
        p += nlen;
    }
    return 0;
}

static void set_err(char *buf, size_t cap, const char *msg) {
    if (!buf || cap == 0) return;
    snprintf(buf, cap, "%s", msg ? msg : "unknown GPU error");
}

int32_t bd_drm_render_node_dev_id(const char *path, uint64_t *out_dev_id) {
    if (!path || !out_dev_id) return -1;
    struct stat st;
    if (stat(path, &st) != 0) return -1;
    if (!S_ISCHR(st.st_mode)) return -1;
    /* DRM major is 226. */
    if (major(st.st_rdev) != 226) return -1;
    *out_dev_id = (uint64_t)st.st_rdev;
    return 0;
}

int32_t bd_egl_enumerate_devices(bd_egl_device_info *out_devs, int32_t max_devs) {
    if (!out_devs || max_devs <= 0) return -1;
    PFNEGLQUERYDEVICESEXTPROC query_devices =
        (PFNEGLQUERYDEVICESEXTPROC)eglGetProcAddress("eglQueryDevicesEXT");
    PFNEGLQUERYDEVICESTRINGEXTPROC query_dev_str =
        (PFNEGLQUERYDEVICESTRINGEXTPROC)eglGetProcAddress("eglQueryDeviceStringEXT");
    if (!query_devices || !query_dev_str) return -1;

    EGLint total = 0;
    if (!query_devices(0, NULL, &total) || total <= 0) return 0;
    if (total > max_devs) total = max_devs;

    EGLDeviceEXT *devs = calloc((size_t)total, sizeof(EGLDeviceEXT));
    if (!devs) return -1;
    EGLint got = 0;
    if (!query_devices(total, devs, &got)) {
        free(devs);
        return -1;
    }

    for (EGLint i = 0; i < got; i++) {
        memset(&out_devs[i], 0, sizeof(out_devs[i]));
        out_devs[i].egl_device = (uint64_t)(uintptr_t)devs[i];
        const char *exts = query_dev_str(devs[i], EGL_EXTENSIONS);
        int is_sw = 0;
        if (has_ext(exts, "EGL_MESA_device_software") ||
            has_ext(exts, "EGL_EXT_device_software")) {
            is_sw = 1;
        }
        const char *rnode = NULL;
        if (has_ext(exts, "EGL_EXT_device_drm_render_node")) {
            rnode = query_dev_str(devs[i], EGL_DRM_RENDER_NODE_FILE_EXT);
        }
        if ((!rnode || !rnode[0]) && has_ext(exts, "EGL_EXT_device_drm")) {
            const char *drm_file = query_dev_str(devs[i], EGL_DRM_DEVICE_FILE_EXT);
            if (drm_file && strstr(drm_file, "/renderD")) {
                rnode = drm_file;
            }
        }
        if (rnode && rnode[0]) {
            uint64_t dev_id = 0;
            if (bd_drm_render_node_dev_id(rnode, &dev_id) == 0) {
                out_devs[i].has_render_node = 1;
                out_devs[i].dev_id = dev_id;
                snprintf(out_devs[i].render_node, sizeof(out_devs[i].render_node), "%s", rnode);
            }
        }
        out_devs[i].is_software = is_sw;
    }
    free(devs);
    return (int32_t)got;
}

int32_t bd_egl_device_count(void) {
    bd_egl_device_info tmp[32];
    return bd_egl_enumerate_devices(tmp, 32);
}

int32_t bd_egl_device_get(int32_t idx, bd_egl_device_info *out_dev) {
    if (!out_dev || idx < 0 || idx >= 32) return -1;
    bd_egl_device_info tmp[32];
    int32_t n = bd_egl_enumerate_devices(tmp, 32);
    if (n <= idx) return -1;
    *out_dev = tmp[idx];
    return 0;
}

static GLuint compile_shader(GLenum type, const char *src) {
    GLuint s = glCreateShader(type);
    if (!s) return 0;
    glShaderSource(s, 1, &src, NULL);
    glCompileShader(s);
    GLint ok = 0;
    glGetShaderiv(s, GL_COMPILE_STATUS, &ok);
    if (!ok) {
        glDeleteShader(s);
        return 0;
    }
    return s;
}

static GLuint link_program(const char *vs_src, const char *fs_src) {
    GLuint vs = compile_shader(GL_VERTEX_SHADER, vs_src);
    GLuint fs = compile_shader(GL_FRAGMENT_SHADER, fs_src);
    if (!vs || !fs) {
        if (vs) glDeleteShader(vs);
        if (fs) glDeleteShader(fs);
        return 0;
    }
    GLuint p = glCreateProgram();
    glAttachShader(p, vs);
    glAttachShader(p, fs);
    glBindAttribLocation(p, 0, "a_pos");
    glLinkProgram(p);
    glDeleteShader(vs);
    glDeleteShader(fs);
    GLint ok = 0;
    glGetProgramiv(p, GL_LINK_STATUS, &ok);
    if (!ok) {
        glDeleteProgram(p);
        return 0;
    }
    return p;
}

static int init_shaders(bd_gpu_ctx *g) {
    /* Y-down logical coordinates map directly to NDC [-1, +1] so glReadPixels row 0 is screen top. */
    static const char *vs_tex =
        "attribute vec2 a_pos;\n"
        "uniform vec2 u_vp;\n"
        "uniform vec4 u_dst;\n"
        "uniform vec4 u_uv;\n"
        "varying vec2 v_uv;\n"
        "void main() {\n"
        "  vec2 px = u_dst.xy + a_pos * u_dst.zw;\n"
        "  vec2 ndc = (px / u_vp) * 2.0 - 1.0;\n"
        "  gl_Position = vec4(ndc, 0.0, 1.0);\n"
        "  v_uv = u_uv.xy + a_pos * u_uv.zw;\n"
        "}\n";
    static const char *fs_tex =
        "precision mediump float;\n"
        "uniform sampler2D u_tex;\n"
        "uniform float u_opaque;\n"
        "varying vec2 v_uv;\n"
        "void main() {\n"
        "  vec4 c = texture2D(u_tex, v_uv);\n"
        "  if (u_opaque > 0.5) c.a = 1.0;\n"
        "  gl_FragColor = c;\n"
        "}\n";
    static const char *vs_solid =
        "attribute vec2 a_pos;\n"
        "uniform vec2 u_vp;\n"
        "uniform vec4 u_dst;\n"
        "void main() {\n"
        "  vec2 px = u_dst.xy + a_pos * u_dst.zw;\n"
        "  vec2 ndc = (px / u_vp) * 2.0 - 1.0;\n"
        "  gl_Position = vec4(ndc, 0.0, 1.0);\n"
        "}\n";
    static const char *fs_solid =
        "precision mediump float;\n"
        "uniform vec4 u_color;\n"
        "void main() {\n"
        "  gl_FragColor = u_color;\n"
        "}\n";

    g->prog_tex = link_program(vs_tex, fs_tex);
    g->prog_solid = link_program(vs_solid, fs_solid);
    if (!g->prog_tex || !g->prog_solid) return -1;

    g->u_tex_vp      = glGetUniformLocation(g->prog_tex, "u_vp");
    g->u_tex_dst     = glGetUniformLocation(g->prog_tex, "u_dst");
    g->u_tex_uv      = glGetUniformLocation(g->prog_tex, "u_uv");
    g->u_tex_sampler = glGetUniformLocation(g->prog_tex, "u_tex");
    g->u_tex_opaque  = glGetUniformLocation(g->prog_tex, "u_opaque");

    g->u_solid_vp    = glGetUniformLocation(g->prog_solid, "u_vp");
    g->u_solid_dst   = glGetUniformLocation(g->prog_solid, "u_dst");
    g->u_solid_color = glGetUniformLocation(g->prog_solid, "u_color");
    return 0;
}

static void query_dmabuf_formats(bd_gpu_ctx *g) {
    const char *exts = eglQueryString(g->dpy, EGL_EXTENSIONS);
    if (!has_ext(exts, "EGL_EXT_image_dma_buf_import")) return;

    PFNEGLQUERYDMABUFFORMATSEXTPROC query_fmts =
        (PFNEGLQUERYDMABUFFORMATSEXTPROC)eglGetProcAddress("eglQueryDmaBufFormatsEXT");
    PFNEGLQUERYDMABUFMODIFIERSEXTPROC query_mods =
        (PFNEGLQUERYDMABUFMODIFIERSEXTPROC)eglGetProcAddress("eglQueryDmaBufModifiersEXT");
    if (!query_fmts) return;

    EGLint n_fmts = 0;
    if (!query_fmts(g->dpy, 0, NULL, &n_fmts) || n_fmts <= 0) return;
    EGLint *fmts = calloc((size_t)n_fmts, sizeof(EGLint));
    if (!fmts) return;
    if (!query_fmts(g->dpy, n_fmts, fmts, &n_fmts)) {
        free(fmts);
        return;
    }

    size_t cap = 64;
    size_t count = 0;
    bd_dmabuf_fmt *list = calloc(cap, sizeof(bd_dmabuf_fmt));
    if (!list) {
        free(fmts);
        return;
    }

    for (EGLint i = 0; i < n_fmts; i++) {
        uint32_t fmt = (uint32_t)fmts[i];
        EGLint n_mods = 0;
        EGLuint64KHR *mods = NULL;
        EGLBoolean *ext_only = NULL;
        if (query_mods && query_mods(g->dpy, (EGLint)fmt, 0, NULL, NULL, &n_mods) && n_mods > 0) {
            mods = calloc((size_t)n_mods, sizeof(EGLuint64KHR));
            ext_only = calloc((size_t)n_mods, sizeof(EGLBoolean));
            if (mods && ext_only && query_mods(g->dpy, (EGLint)fmt, n_mods, mods, ext_only, &n_mods)) {
                for (EGLint j = 0; j < n_mods; j++) {
                    if (ext_only[j]) continue;
                    if (count == cap) {
                        cap *= 2;
                        bd_dmabuf_fmt *nl = realloc(list, cap * sizeof(bd_dmabuf_fmt));
                        if (!nl) break;
                        list = nl;
                    }
                    list[count].fourcc = fmt;
                    list[count].modifier = (uint64_t)mods[j];
                    count++;
                }
            }
            free(mods);
            free(ext_only);
        }
        if (count == cap) {
            cap *= 2;
            bd_dmabuf_fmt *nl = realloc(list, cap * sizeof(bd_dmabuf_fmt));
            if (!nl) break;
            list = nl;
        }
        list[count].fourcc = fmt;
        list[count].modifier = DRM_FORMAT_MOD_INVALID;
        count++;
    }
    free(fmts);
    g->dmabuf_fmts = list;
    g->dmabuf_fmt_count = (uint32_t)count;
}

int32_t bd_gpu_create(uint64_t egl_device, bd_gpu_info *out_info, char *err_buf, size_t err_cap) {
    if (!egl_device || !out_info) {
        set_err(err_buf, err_cap, "invalid arguments to bd_gpu_create");
        return -1;
    }
    memset(out_info, 0, sizeof(*out_info));

    PFNEGLGETPLATFORMDISPLAYEXTPROC get_platform_dpy =
        (PFNEGLGETPLATFORMDISPLAYEXTPROC)eglGetProcAddress("eglGetPlatformDisplayEXT");
    if (!get_platform_dpy) {
        set_err(err_buf, err_cap, "eglGetPlatformDisplayEXT unavailable");
        return -1;
    }
    EGLDisplay dpy = get_platform_dpy(EGL_PLATFORM_DEVICE_EXT, (void *)(uintptr_t)egl_device, NULL);
    if (dpy == EGL_NO_DISPLAY) {
        set_err(err_buf, err_cap, "creating the EGL display failed");
        return -1;
    }
    EGLint major = 0, minor = 0;
    if (!eglInitialize(dpy, &major, &minor)) {
        set_err(err_buf, err_cap, "eglInitialize failed");
        return -1;
    }
    if (!eglBindAPI(EGL_OPENGL_ES_API)) {
        eglTerminate(dpy);
        set_err(err_buf, err_cap, "eglBindAPI(EGL_OPENGL_ES_API) failed");
        return -1;
    }

    const char *exts = eglQueryString(dpy, EGL_EXTENSIONS);
    int robust = has_ext(exts, "EGL_EXT_create_context_robustness");
    EGLConfig cfg = NULL;
    EGLint cfg_count = 0;
    EGLContext ctx = EGL_NO_CONTEXT;

    if (robust) {
        const EGLint cfg_attrs[] = {
            EGL_SURFACE_TYPE, 0,
            EGL_RENDERABLE_TYPE, EGL_OPENGL_ES2_BIT,
            EGL_NONE
        };
        if (!eglChooseConfig(dpy, cfg_attrs, &cfg, 1, &cfg_count) || cfg_count <= 0) {
            eglTerminate(dpy);
            set_err(err_buf, err_cap, "choosing robust headless EGL config failed");
            return -1;
        }
        const EGLint ctx_attrs[] = {
            EGL_CONTEXT_CLIENT_VERSION, 2,
            EGL_CONTEXT_OPENGL_ROBUST_ACCESS_EXT, EGL_TRUE,
            EGL_CONTEXT_OPENGL_RESET_NOTIFICATION_STRATEGY_EXT, EGL_LOSE_CONTEXT_ON_RESET_EXT,
            EGL_NONE
        };
        ctx = eglCreateContext(dpy, cfg, EGL_NO_CONTEXT, ctx_attrs);
        if (ctx == EGL_NO_CONTEXT) {
            EGLint err = eglGetError();
            eglTerminate(dpy);
            if (err_buf && err_cap > 0) {
                snprintf(err_buf, err_cap, "creating robust EGL context failed: 0x%x", (unsigned)err);
            }
            return -1;
        }
    } else {
        EGLConfig use_cfg = EGL_NO_CONFIG_KHR;
        if (!has_ext(exts, "EGL_KHR_no_config_context")) {
            const EGLint cfg_attrs[] = {
                EGL_SURFACE_TYPE, 0,
                EGL_RENDERABLE_TYPE, EGL_OPENGL_ES2_BIT,
                EGL_NONE
            };
            if (eglChooseConfig(dpy, cfg_attrs, &cfg, 1, &cfg_count) && cfg_count > 0) {
                use_cfg = cfg;
            }
        }
        const EGLint ctx_attrs[] = {
            EGL_CONTEXT_CLIENT_VERSION, 2,
            EGL_NONE
        };
        ctx = eglCreateContext(dpy, use_cfg, EGL_NO_CONTEXT, ctx_attrs);
        if (ctx == EGL_NO_CONTEXT) {
            eglTerminate(dpy);
            set_err(err_buf, err_cap, "creating EGL context failed");
            return -1;
        }
    }

    if (!eglMakeCurrent(dpy, EGL_NO_SURFACE, EGL_NO_SURFACE, ctx)) {
        eglDestroyContext(dpy, ctx);
        eglTerminate(dpy);
        set_err(err_buf, err_cap, "eglMakeCurrent(surfaceless) failed");
        return -1;
    }

    bd_gpu_ctx *g = calloc(1, sizeof(bd_gpu_ctx));
    if (!g) {
        eglMakeCurrent(dpy, EGL_NO_SURFACE, EGL_NO_SURFACE, EGL_NO_CONTEXT);
        eglDestroyContext(dpy, ctx);
        eglTerminate(dpy);
        set_err(err_buf, err_cap, "out of memory");
        return -1;
    }
    g->dpy = dpy;
    g->ctx = ctx;
    g->has_robust_context = robust;
    g->next_tex_id = 1;
    g->create_image = (PFNEGLCREATEIMAGEKHRPROC)eglGetProcAddress("eglCreateImageKHR");
    g->destroy_image = (PFNEGLDESTROYIMAGEKHRPROC)eglGetProcAddress("eglDestroyImageKHR");
    g->image_target_tex2d = (PFNGLEGLIMAGETARGETTEXTURE2DOESPROC)eglGetProcAddress("glEGLImageTargetTexture2DOES");

    const char *gl_exts = (const char *)glGetString(GL_EXTENSIONS);
    if (has_ext(gl_exts, "GL_KHR_robustness")) {
        g->reset_probe = (pfn_get_reset_status)eglGetProcAddress("glGetGraphicsResetStatusKHR");
    } else if (has_ext(gl_exts, "GL_EXT_robustness")) {
        g->reset_probe = (pfn_get_reset_status)eglGetProcAddress("glGetGraphicsResetStatusEXT");
    }

    if (init_shaders(g) != 0) {
        bd_gpu_destroy((uint64_t)(uintptr_t)g);
        set_err(err_buf, err_cap, "compiling GLES2 compositor shaders failed");
        return -1;
    }

    const char *renderer = (const char *)glGetString(GL_RENDERER);
    if (renderer) {
        snprintf(out_info->gl_renderer, sizeof(out_info->gl_renderer), "%s", renderer);
    }

    query_dmabuf_formats(g);

    out_info->gpu = (uint64_t)(uintptr_t)g;
    out_info->has_robust_context = g->has_robust_context;
    out_info->has_reset_probe = (g->reset_probe != NULL) ? 1 : 0;
    out_info->dmabuf_format_count = g->dmabuf_fmt_count;
    return 0;
}

void bd_gpu_destroy(uint64_t gpu_handle) {
    bd_gpu_ctx *g = (bd_gpu_ctx *)(uintptr_t)gpu_handle;
    if (!g) return;
    if (g->dpy != EGL_NO_DISPLAY && g->ctx != EGL_NO_CONTEXT) {
        if (eglMakeCurrent(g->dpy, EGL_NO_SURFACE, EGL_NO_SURFACE, g->ctx)) {
            for (size_t i = 0; i < g->tex_count; i++) {
                if (g->textures[i].gl_tex) glDeleteTextures(1, &g->textures[i].gl_tex);
                if (g->textures[i].egl_image && g->destroy_image) {
                    g->destroy_image(g->dpy, g->textures[i].egl_image);
                }
            }
            if (g->cur_fbo) glDeleteFramebuffers(1, &g->cur_fbo);
            if (g->cur_fbo_tex) glDeleteTextures(1, &g->cur_fbo_tex);
            if (g->prog_tex) glDeleteProgram(g->prog_tex);
            if (g->prog_solid) glDeleteProgram(g->prog_solid);
            eglMakeCurrent(g->dpy, EGL_NO_SURFACE, EGL_NO_SURFACE, EGL_NO_CONTEXT);
        }
        eglDestroyContext(g->dpy, g->ctx);
        eglTerminate(g->dpy);
    }
    free(g->textures);
    free(g->dmabuf_fmts);
    free(g);
}

int64_t bd_gpu_reset_status(uint64_t gpu_handle) {
    bd_gpu_ctx *g = (bd_gpu_ctx *)(uintptr_t)gpu_handle;
    if (!g) return -1;
    if (!eglMakeCurrent(g->dpy, EGL_NO_SURFACE, EGL_NO_SURFACE, g->ctx)) {
        if (eglGetError() == EGL_CONTEXT_LOST) {
            return 0x8255; /* GL_UNKNOWN_CONTEXT_RESET */
        }
        return -1;
    }
    if (g->reset_probe) {
        return (int64_t)g->reset_probe();
    }
    return 0;
}

int32_t bd_gpu_dmabuf_format_get(uint64_t gpu_handle, uint32_t idx, uint32_t *out_fourcc, uint64_t *out_modifier) {
    bd_gpu_ctx *g = (bd_gpu_ctx *)(uintptr_t)gpu_handle;
    if (!g || idx >= g->dmabuf_fmt_count || !out_fourcc || !out_modifier) return -1;
    *out_fourcc = g->dmabuf_fmts[idx].fourcc;
    *out_modifier = g->dmabuf_fmts[idx].modifier;
    return 0;
}

static bd_tex_entry *find_tex(bd_gpu_ctx *g, uint64_t id) {
    for (size_t i = 0; i < g->tex_count; i++) {
        if (g->textures[i].id == id) return &g->textures[i];
    }
    return NULL;
}

static uint64_t register_tex(bd_gpu_ctx *g, GLuint gl_tex, EGLImageKHR img) {
    if (g->tex_count == g->tex_cap) {
        size_t ncap = g->tex_cap ? g->tex_cap * 2 : 32;
        bd_tex_entry *nt = realloc(g->textures, ncap * sizeof(bd_tex_entry));
        if (!nt) return 0;
        g->textures = nt;
        g->tex_cap = ncap;
    }
    uint64_t id = g->next_tex_id++;
    g->textures[g->tex_count].id = id;
    g->textures[g->tex_count].gl_tex = gl_tex;
    g->textures[g->tex_count].egl_image = img;
    g->tex_count++;
    return id;
}

uint64_t bd_gpu_upload_shm(uint64_t gpu_handle, int32_t width, int32_t height, int32_t stride,
                           uint32_t wl_shm_format, const uint8_t *pixels, uint64_t existing_tex) {
    bd_gpu_ctx *g = (bd_gpu_ctx *)(uintptr_t)gpu_handle;
    if (!g || !pixels || width <= 0 || height <= 0 || stride < width * 4) return 0;
    if (!eglMakeCurrent(g->dpy, EGL_NO_SURFACE, EGL_NO_SURFACE, g->ctx)) return 0;

    /* WL_SHM_FORMAT_ARGB8888 = 0, WL_SHM_FORMAT_XRGB8888 = 1 (BGRA in LE memory). */
    int opaque = (wl_shm_format == 1);
    size_t rgba_len = (size_t)width * (size_t)height * 4;
    uint8_t *rgba = malloc(rgba_len);
    if (!rgba) return 0;
    for (int32_t y = 0; y < height; y++) {
        const uint8_t *src = pixels + (size_t)y * (size_t)stride;
        uint8_t *dst = rgba + (size_t)y * (size_t)width * 4;
        for (int32_t x = 0; x < width; x++) {
            uint8_t b = src[x * 4 + 0];
            uint8_t gr = src[x * 4 + 1];
            uint8_t r = src[x * 4 + 2];
            uint8_t a = opaque ? 255 : src[x * 4 + 3];
            dst[x * 4 + 0] = r;
            dst[x * 4 + 1] = gr;
            dst[x * 4 + 2] = b;
            dst[x * 4 + 3] = a;
        }
    }

    GLuint gl_tex = 0;
    uint64_t ret_id = 0;
    bd_tex_entry *ent = existing_tex ? find_tex(g, existing_tex) : NULL;
    if (ent && ent->egl_image == EGL_NO_IMAGE_KHR) {
        gl_tex = ent->gl_tex;
        ret_id = ent->id;
    } else {
        glGenTextures(1, &gl_tex);
        ret_id = register_tex(g, gl_tex, EGL_NO_IMAGE_KHR);
        if (!ret_id) {
            glDeleteTextures(1, &gl_tex);
            free(rgba);
            return 0;
        }
    }

    glBindTexture(GL_TEXTURE_2D, gl_tex);
    glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MIN_FILTER, GL_LINEAR);
    glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MAG_FILTER, GL_LINEAR);
    glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_WRAP_S, GL_CLAMP_TO_EDGE);
    glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_WRAP_T, GL_CLAMP_TO_EDGE);
    glPixelStorei(GL_UNPACK_ALIGNMENT, 4);
    glTexImage2D(GL_TEXTURE_2D, 0, GL_RGBA, width, height, 0, GL_RGBA, GL_UNSIGNED_BYTE, rgba);
    glBindTexture(GL_TEXTURE_2D, 0);
    free(rgba);
    return ret_id;
}

uint64_t bd_gpu_import_dmabuf(uint64_t gpu_handle, int32_t width, int32_t height, uint32_t fourcc,
                              uint32_t flags, int32_t num_planes,
                              const bd_dmabuf_planes *planes) {
    (void)flags;
    bd_gpu_ctx *g = (bd_gpu_ctx *)(uintptr_t)gpu_handle;
    if (!g || !g->create_image || !g->image_target_tex2d || width <= 0 || height <= 0 ||
        num_planes <= 0 || num_planes > 4 || !planes) {
        return 0;
    }
    const int32_t  *fds = planes->fds;
    const uint32_t *offsets = planes->offsets;
    const uint32_t *strides = planes->strides;
    const uint64_t *modifiers = planes->modifiers;
    if (!eglMakeCurrent(g->dpy, EGL_NO_SURFACE, EGL_NO_SURFACE, g->ctx)) return 0;

    static const EGLint plane_fd_keys[4] = {
        EGL_DMA_BUF_PLANE0_FD_EXT, EGL_DMA_BUF_PLANE1_FD_EXT,
        EGL_DMA_BUF_PLANE2_FD_EXT, EGL_DMA_BUF_PLANE3_FD_EXT
    };
    static const EGLint plane_off_keys[4] = {
        EGL_DMA_BUF_PLANE0_OFFSET_EXT, EGL_DMA_BUF_PLANE1_OFFSET_EXT,
        EGL_DMA_BUF_PLANE2_OFFSET_EXT, EGL_DMA_BUF_PLANE3_OFFSET_EXT
    };
    static const EGLint plane_pitch_keys[4] = {
        EGL_DMA_BUF_PLANE0_PITCH_EXT, EGL_DMA_BUF_PLANE1_PITCH_EXT,
        EGL_DMA_BUF_PLANE2_PITCH_EXT, EGL_DMA_BUF_PLANE3_PITCH_EXT
    };
    static const EGLint plane_mod_lo_keys[4] = {
        EGL_DMA_BUF_PLANE0_MODIFIER_LO_EXT, EGL_DMA_BUF_PLANE1_MODIFIER_LO_EXT,
        EGL_DMA_BUF_PLANE2_MODIFIER_LO_EXT, EGL_DMA_BUF_PLANE3_MODIFIER_LO_EXT
    };
    static const EGLint plane_mod_hi_keys[4] = {
        EGL_DMA_BUF_PLANE0_MODIFIER_HI_EXT, EGL_DMA_BUF_PLANE1_MODIFIER_HI_EXT,
        EGL_DMA_BUF_PLANE2_MODIFIER_HI_EXT, EGL_DMA_BUF_PLANE3_MODIFIER_HI_EXT
    };

    EGLint attrs[64];
    int k = 0;
    attrs[k++] = EGL_WIDTH;               attrs[k++] = width;
    attrs[k++] = EGL_HEIGHT;              attrs[k++] = height;
    attrs[k++] = EGL_LINUX_DRM_FOURCC_EXT; attrs[k++] = (EGLint)fourcc;
    for (int i = 0; i < num_planes; i++) {
        attrs[k++] = plane_fd_keys[i];    attrs[k++] = fds[i];
        attrs[k++] = plane_off_keys[i];   attrs[k++] = (EGLint)offsets[i];
        attrs[k++] = plane_pitch_keys[i]; attrs[k++] = (EGLint)strides[i];
        if (modifiers[i] != DRM_FORMAT_MOD_INVALID) {
            attrs[k++] = plane_mod_lo_keys[i]; attrs[k++] = (EGLint)(modifiers[i] & 0xffffffffu);
            attrs[k++] = plane_mod_hi_keys[i]; attrs[k++] = (EGLint)(modifiers[i] >> 32);
        }
    }
    attrs[k++] = EGL_NONE;

    EGLImageKHR img = g->create_image(g->dpy, EGL_NO_CONTEXT, EGL_LINUX_DMA_BUF_EXT, NULL, attrs);
    if (img == EGL_NO_IMAGE_KHR) return 0;

    GLuint gl_tex = 0;
    glGenTextures(1, &gl_tex);
    glBindTexture(GL_TEXTURE_2D, gl_tex);
    glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MIN_FILTER, GL_LINEAR);
    glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MAG_FILTER, GL_LINEAR);
    glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_WRAP_S, GL_CLAMP_TO_EDGE);
    glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_WRAP_T, GL_CLAMP_TO_EDGE);
    g->image_target_tex2d(GL_TEXTURE_2D, (GLeglImageOES)img);
    GLenum err = glGetError();
    glBindTexture(GL_TEXTURE_2D, 0);
    if (err != GL_NO_ERROR) {
        glDeleteTextures(1, &gl_tex);
        if (g->destroy_image) g->destroy_image(g->dpy, img);
        return 0;
    }

    uint64_t id = register_tex(g, gl_tex, img);
    if (!id) {
        glDeleteTextures(1, &gl_tex);
        if (g->destroy_image) g->destroy_image(g->dpy, img);
        return 0;
    }
    return id;
}

void bd_gpu_destroy_texture(uint64_t gpu_handle, uint64_t tex_handle) {
    bd_gpu_ctx *g = (bd_gpu_ctx *)(uintptr_t)gpu_handle;
    if (!g || !tex_handle) return;
    for (size_t i = 0; i < g->tex_count; i++) {
        if (g->textures[i].id == tex_handle) {
            if (eglMakeCurrent(g->dpy, EGL_NO_SURFACE, EGL_NO_SURFACE, g->ctx)) {
                if (g->textures[i].gl_tex) glDeleteTextures(1, &g->textures[i].gl_tex);
                if (g->textures[i].egl_image && g->destroy_image) {
                    g->destroy_image(g->dpy, g->textures[i].egl_image);
                }
            }
            g->textures[i] = g->textures[g->tex_count - 1];
            g->tex_count--;
            return;
        }
    }
}

int32_t bd_gpu_render_begin(uint64_t gpu_handle, int32_t width, int32_t height,
                            float r, float g_col, float b, float a) {
    bd_gpu_ctx *g = (bd_gpu_ctx *)(uintptr_t)gpu_handle;
    if (!g || width <= 0 || height <= 0) return -1;
    if (!eglMakeCurrent(g->dpy, EGL_NO_SURFACE, EGL_NO_SURFACE, g->ctx)) return -1;

    if (g->cur_fbo) {
        glDeleteFramebuffers(1, &g->cur_fbo);
        g->cur_fbo = 0;
    }
    if (g->cur_fbo_tex) {
        glDeleteTextures(1, &g->cur_fbo_tex);
        g->cur_fbo_tex = 0;
    }

    glGenTextures(1, &g->cur_fbo_tex);
    glBindTexture(GL_TEXTURE_2D, g->cur_fbo_tex);
    glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MIN_FILTER, GL_NEAREST);
    glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MAG_FILTER, GL_NEAREST);
    glTexImage2D(GL_TEXTURE_2D, 0, GL_RGBA, width, height, 0, GL_RGBA, GL_UNSIGNED_BYTE, NULL);

    glGenFramebuffers(1, &g->cur_fbo);
    glBindFramebuffer(GL_FRAMEBUFFER, g->cur_fbo);
    glFramebufferTexture2D(GL_FRAMEBUFFER, GL_COLOR_ATTACHMENT0, GL_TEXTURE_2D, g->cur_fbo_tex, 0);
    if (glCheckFramebufferStatus(GL_FRAMEBUFFER) != GL_FRAMEBUFFER_COMPLETE) {
        glBindFramebuffer(GL_FRAMEBUFFER, 0);
        glDeleteFramebuffers(1, &g->cur_fbo);
        glDeleteTextures(1, &g->cur_fbo_tex);
        g->cur_fbo = 0;
        g->cur_fbo_tex = 0;
        return -1;
    }

    g->cur_w = width;
    g->cur_h = height;
    glViewport(0, 0, width, height);
    glDisable(GL_DEPTH_TEST);
    glDisable(GL_SCISSOR_TEST);
    glEnable(GL_BLEND);
    glBlendFunc(GL_ONE, GL_ONE_MINUS_SRC_ALPHA);
    glClearColor(r, g_col, b, a);
    glClear(GL_COLOR_BUFFER_BIT);
    return 0;
}

static const GLfloat k_unit_quad[8] = {
    0.0f, 0.0f,
    1.0f, 0.0f,
    0.0f, 1.0f,
    1.0f, 1.0f
};

void bd_gpu_render_tex(uint64_t gpu_handle, uint64_t tex_handle,
                       float src_x, float src_y, float src_w, float src_h,
                       float tex_w, float tex_h,
                       float dst_x, float dst_y, float dst_w, float dst_h,
                       int32_t y_invert, int32_t opaque) {
    bd_gpu_ctx *g = (bd_gpu_ctx *)(uintptr_t)gpu_handle;
    if (!g || !g->cur_fbo || tex_w <= 0.0f || tex_h <= 0.0f) return;
    bd_tex_entry *ent = find_tex(g, tex_handle);
    if (!ent) return;

    float u0 = src_x / tex_w;
    float uw = src_w / tex_w;
    float v0 = src_y / tex_h;
    float vh = src_h / tex_h;
    if (y_invert) {
        v0 = (src_y + src_h) / tex_h;
        vh = -vh;
    }

    glUseProgram(g->prog_tex);
    glActiveTexture(GL_TEXTURE0);
    glBindTexture(GL_TEXTURE_2D, ent->gl_tex);
    glUniform1i(g->u_tex_sampler, 0);
    glUniform2f(g->u_tex_vp, (float)g->cur_w, (float)g->cur_h);
    glUniform4f(g->u_tex_dst, dst_x, dst_y, dst_w, dst_h);
    glUniform4f(g->u_tex_uv, u0, v0, uw, vh);
    glUniform1f(g->u_tex_opaque, opaque ? 1.0f : 0.0f);

    glEnableVertexAttribArray(0);
    glVertexAttribPointer(0, 2, GL_FLOAT, GL_FALSE, 0, k_unit_quad);
    glDrawArrays(GL_TRIANGLE_STRIP, 0, 4);
    glDisableVertexAttribArray(0);
    glBindTexture(GL_TEXTURE_2D, 0);
}

void bd_gpu_render_solid(uint64_t gpu_handle,
                         float dst_x, float dst_y, float dst_w, float dst_h,
                         float r, float g_col, float b, float a) {
    bd_gpu_ctx *g = (bd_gpu_ctx *)(uintptr_t)gpu_handle;
    if (!g || !g->cur_fbo) return;
    glUseProgram(g->prog_solid);
    glUniform2f(g->u_solid_vp, (float)g->cur_w, (float)g->cur_h);
    glUniform4f(g->u_solid_dst, dst_x, dst_y, dst_w, dst_h);
    glUniform4f(g->u_solid_color, r * a, g_col * a, b * a, a);

    glEnableVertexAttribArray(0);
    glVertexAttribPointer(0, 2, GL_FLOAT, GL_FALSE, 0, k_unit_quad);
    glDrawArrays(GL_TRIANGLE_STRIP, 0, 4);
    glDisableVertexAttribArray(0);
}

int32_t bd_gpu_render_end_readback(uint64_t gpu_handle, int32_t width, int32_t height,
                                   uint8_t *out_rgba, size_t out_len) {
    bd_gpu_ctx *g = (bd_gpu_ctx *)(uintptr_t)gpu_handle;
    if (!g || !g->cur_fbo || !out_rgba) return -1;
    size_t need = (size_t)width * (size_t)height * 4;
    if (out_len < need || width != g->cur_w || height != g->cur_h) return -1;

    glFinish();
    glPixelStorei(GL_PACK_ALIGNMENT, 4);
    glReadPixels(0, 0, width, height, GL_RGBA, GL_UNSIGNED_BYTE, out_rgba);
    GLenum err = glGetError();

    glBindFramebuffer(GL_FRAMEBUFFER, 0);
    glDeleteFramebuffers(1, &g->cur_fbo);
    glDeleteTextures(1, &g->cur_fbo_tex);
    g->cur_fbo = 0;
    g->cur_fbo_tex = 0;

    if (err != GL_NO_ERROR) return -1;

    /* Composited alpha is meaningless for a screenshot; make it opaque. */
    size_t px = (size_t)width * (size_t)height;
    for (size_t i = 0; i < px; i++) {
        out_rgba[i * 4 + 3] = 255;
    }
    return 0;
}
