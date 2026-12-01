// wick-renderer (macOS): CEF offscreen renderer with stealth patches.
//
// Modes:
//   One-shot: wick-renderer <url> [--cookie name=value]
//             → outputs rendered HTML to stdout
//   Daemon:   wick-renderer (no args)
//             → reads URLs from stdin, writes length-prefixed HTML to stdout
//
// Protocol version marker — bump when the stdin protocol or poller
// semantics change. install-cef-mac.sh greps the installed binary for
// this exact string and force-rebuilds if missing. Keep this string
// stable and grep-friendly.
//
// History:
//   v2-selector  : URL\tSELECTOR stdin protocol, selector-aware poller.
//   v3-cf-aware  : poller refuses to dump while a Cloudflare challenge
//                  interstitial is on screen, so chroniclingamerica.loc.gov
//                  and similar JS-challenge pages capture real content.
//   v4-waf-token : the dump ends with AWS WAF's token, if the page holds one,
//                  and the page's host, as <!--wick-aws-waf-token:TOKEN@HOST-->
//                  for wick to reuse.
//                  macOS: --use-mock-keychain (no keychain password prompt).
//   v5-source-fallback : a page that runs no scripts (CSP sandbox) is read
//                  through CEF's get_source instead of returning nothing.
//   v6-cef158    : built against CEF 158 (Chromium 158), up from 144. The
//                  protocol is unchanged; the marker moves so installed
//                  CEF 144 renderers are rebuilt.
//   v7-chrome-hints : the user agent and client hints of a regular Chrome
//                  (the "Google Chrome" brand, full version list), set over
//                  the DevTools protocol (stealth.h).
__attribute__((used)) static const char WICK_RENDERER_PROTOCOL[] =
    "WICK_RENDERER_PROTOCOL=v7-chrome-hints";
// The rendered DOM, plus AWS WAF's challenge token when the page holds one,
// as a trailing comment that wick strips (see rust/src/waf_token.rs). Wick
// sends the token on later network-stack requests to the same site, so only
// the first fetch has to render. aws-waf-token is set by the challenge's
// own script, so it is visible to document.cookie.
//
// The trailer names the page's own host (after any redirects), which is
// whose cookie document.cookie returned. Reading document.cookie throws in
// a sandboxed document, which must not stop the dump.
#define DUMP_EXPR "document.documentElement.outerHTML+(function(){" \
    "try{var c=document.cookie.split('; ');" \
    "for(var i=0;i<c.length;i++){" \
    "if(c[i].indexOf('aws-waf-token=')===0)" \
    "return '<!--wick-aws-waf-token:'+c[i].slice(14)+'@'+location.hostname+'-->';}" \
    "}catch(e){}" \
    "return '';})()"

//
// Features:
//   - Stealth patches injected at on_load_start + on_load_end fixup
//   - Smart content polling (waits for SPA hydration)
//   - Rendered DOM capture via console.log; get_source when scripts are blocked
//   - CAPTCHA iframe detection and auto-click
//   - WebGL support via macOS Metal/OpenGL
//   - Cookie injection for CAPTCHA retry

#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <libgen.h>
#include <mach-o/dyld.h>
#include <unistd.h>
#include <fcntl.h>
#include <time.h>

#import <Cocoa/Cocoa.h>

#include "stealth.h"
#include "include/capi/cef_app_capi.h"
#include "include/capi/cef_browser_capi.h"
#include "include/capi/cef_client_capi.h"
#include "include/capi/cef_display_handler_capi.h"
#include "include/capi/cef_frame_capi.h"
#include "include/capi/cef_life_span_handler_capi.h"
#include "include/capi/cef_load_handler_capi.h"
#include "include/capi/cef_render_handler_capi.h"
#include "include/capi/cef_string_visitor_capi.h"
#include "include/cef_api_hash.h"

// ── State ─────────────────────────────────────────────────────

static cef_browser_t* g_browser = NULL;
static int g_load_done = 0;
static int g_source_done = 0;
static char* g_html = NULL;
static size_t g_html_len = 0;
static int g_click_x = -1;
static int g_click_y = -1;
static int g_clicked = 0;
static char g_marker[32];
static char g_click_prefix[48];
// Ping state for pages that block scripts (see wick_send_ping).
static int g_ping_seen = 0;
static long long g_ping_sent_ms = 0;
// One get_source fallback per render; replies tagged with an older render's
// generation (a slow reply after the render moved on) are ignored.
static int g_fallback_tried = 0;
static int g_render_gen = 0;
// Unanswered pings in a row: a busy page (a proof-of-work challenge) can
// miss one, so only a second miss means scripts are blocked.
static int g_ping_strikes = 0;
static char g_cookie[2048] = {};
// Optional CSS selector to wait for before dumping the DOM. Set per-render
// via the daemon stdin protocol (URL\tSELECTOR\n). Empty = no selector,
// use the smart-content-stability poller. JS-escaped quotes are the
// caller's responsibility; we splice the value verbatim into a JS string
// literal so use simple CSS (data-testid, classes, ids) — not selectors
// containing single quotes or backslashes.
static char g_selector[256] = {};

static void init_marker(void) {
    FILE* f = fopen("/dev/urandom", "r");
    unsigned char buf[24];
    if (f && fread(buf, 1, sizeof(buf), f) == sizeof(buf)) {
        for (int i = 0; i < 12; i++)
            snprintf(g_marker + i*2, 3, "%02x", buf[i]);
        for (int i = 0; i < 12; i++)
            snprintf(g_click_prefix + i*2, 3, "%02x", buf[12+i]);
        fclose(f);
    } else {
        snprintf(g_marker, sizeof(g_marker), "_%d_%ld_", getpid(), (long)time(NULL));
        snprintf(g_click_prefix, sizeof(g_click_prefix), "_c%d_", getpid());
    }
}

// ── Ref counting ──────────────────────────────────────────────

static void CEF_CALLBACK add_ref(cef_base_ref_counted_t* self) { (void)self; }
static int CEF_CALLBACK release_fn(cef_base_ref_counted_t* self) { (void)self; return 1; }
static int CEF_CALLBACK has_one(cef_base_ref_counted_t* self) { (void)self; return 1; }
static int CEF_CALLBACK has_any(cef_base_ref_counted_t* self) { (void)self; return 1; }

static void init_base(cef_base_ref_counted_t* base, size_t size) {
    base->size = size;
    base->add_ref = add_ref;
    base->release = release_fn;
    base->has_one_ref = has_one;
    base->has_at_least_one_ref = has_any;
}

// ── Display handler — captures console.log for DOM dump ───────

// The DOM dump arrives as page-visible console output, so a page can forge
// the AWS WAF token trailer (see DUMP_EXPR). Only a trailer at the very end
// of the dump counts (wick parses nothing else), and it is kept only when
// the host it names is the main frame's actual host, read through CEF
// rather than from the page. A rejected trailer is cut off and the new end
// checked the same way, so cutting can't expose a forged one behind it.
// Returns the length to keep.
static int wick_frame_host_is(cef_browser_t* browser, const char* host, size_t hl) {
    int ok = 0;
    cef_frame_t* frame = browser ? browser->get_main_frame(browser) : NULL;
    if (!frame) return 0;
    cef_string_userfree_t u = frame->get_url(frame);
    if (u) {
        cef_string_utf8_t url = {};
        cef_string_utf16_to_utf8(u->str, u->length, &url);
        const char* p = url.str ? strstr(url.str, "://") : NULL;
        if (p) {
            p += 3;
            size_t n = strcspn(p, "/:?#@");
            ok = hl > 0 && n == hl && strncasecmp(p, host, hl) == 0;
        }
        cef_string_utf8_clear(&url);
        cef_string_userfree_free(u);
    }
    frame->base.release(&frame->base);
    return ok;
}

static size_t wick_trusted_dump_len(cef_browser_t* browser, const char* html, size_t len) {
    static const char tag[] = "<!--wick-aws-waf-token:";
    size_t tl = sizeof(tag) - 1;
    for (;;) {
        size_t end = len;
        while (end > 0 && (html[end - 1] == ' ' || html[end - 1] == '\n' ||
                           html[end - 1] == '\r' || html[end - 1] == '\t')) {
            end--;
        }
        if (end < tl + 3 || memcmp(html + end - 3, "-->", 3) != 0) return len;
        size_t start = (size_t)-1;
        for (size_t i = end - 3 - tl + 1; i-- > 0;) {
            if (memcmp(html + i, tag, tl) == 0) { start = i; break; }
        }
        if (start == (size_t)-1) return len;
        const char* body = html + start + tl;
        size_t bl = end - 3 - (start + tl);
        // The trailer is this tag's comment only if it closes at the end.
        for (size_t i = 0; i + 3 <= bl; i++) {
            if (memcmp(body + i, "-->", 3) == 0) return len;
        }
        const char* at = NULL;
        for (size_t i = bl; i-- > 0;) {
            if (body[i] == '@') { at = body + i; break; }
        }
        if (at && wick_frame_host_is(browser, at + 1, (size_t)(body + bl - at - 1))) return len;
        len = start;
    }
}

static int CEF_CALLBACK on_console_message(
    cef_display_handler_t* self, cef_browser_t* browser,
    cef_log_severity_t level, const cef_string_t* message,
    const cef_string_t* source, int line) {
    (void)self; (void)browser; (void)level; (void)source; (void)line;
    if (!message || !message->str || g_source_done) return 0;

    cef_string_utf8_t utf8 = {};
    cef_string_utf16_to_utf8(message->str, message->length, &utf8);

    // Click coordinates from CAPTCHA detection
    size_t cplen = strlen(g_click_prefix);
    if (utf8.length > cplen && strncmp(utf8.str, g_click_prefix, cplen) == 0) {
        g_ping_seen = 1;  // any message from our injected scripts
        int x = 0, y = 0;
        if (sscanf(utf8.str + cplen, "%d,%d", &x, &y) == 2) {
            g_click_x = x;
            g_click_y = y;
        }
        cef_string_utf8_clear(&utf8);
        return 1;
    }

    // Content marker — rendered outerHTML
    if (utf8.length > strlen(g_marker) &&
        strncmp(utf8.str, g_marker, strlen(g_marker)) == 0) {
        const char* html = utf8.str + strlen(g_marker);
        size_t html_len = utf8.length - strlen(g_marker);
        html_len = wick_trusted_dump_len(browser, html, html_len);
        free(g_html);
        g_html = malloc(html_len);
        if (g_html) {
            memcpy(g_html, html, html_len);
            g_html_len = html_len;
        }
        g_source_done = 1;
    }

    cef_string_utf8_clear(&utf8);
    return 0;
}

static cef_display_handler_t g_display_handler;

// ── String visitor (fallback) ─────────────────────────────────

typedef struct {
    cef_string_visitor_t visitor;
    int gen;
} wick_visitor_t;

static void CEF_CALLBACK visitor_visit(cef_string_visitor_t* self,
                                        const cef_string_t* string) {
    if (g_source_done || ((wick_visitor_t*)self)->gen != g_render_gen) return;
    free(g_html);
    g_html = NULL;
    g_html_len = 0;
    if (string && string->str) {
        cef_string_utf8_t utf8 = {};
        cef_string_utf16_to_utf8(string->str, string->length, &utf8);
        // The same trailer check as a console dump: a page's own source can
        // carry a forged token trailer too.
        size_t keep = wick_trusted_dump_len(g_browser, utf8.str, utf8.length);
        g_html = malloc(keep ? keep : 1);
        if (g_html) {
            memcpy(g_html, utf8.str, keep);
            g_html_len = keep;
        }
        cef_string_utf8_clear(&utf8);
    }
    g_source_done = 1;
}


// ── Pages that block scripts ──────────────────────────────────
// Every dump above is injected JavaScript. A page served with a CSP
// `sandbox` (raw.githubusercontent.com and others) runs none of it, so it
// would never dump. A ping sent with the content poller tells whether
// scripts run: if it hasn't come back after two tries 4 s apart, or a dump never arrives
// by a timeout, take the frame's source through CEF instead.

static long long wick_now_ms(void) {
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return (long long)ts.tv_sec * 1000 + ts.tv_nsec / 1000000;
}

static void wick_send_ping(void) {
    g_ping_seen = 0;
    g_ping_sent_ms = 0;
    if (!g_browser) return;
    cef_frame_t* f = g_browser->get_main_frame(g_browser);
    if (!f) return;
    char js[128];
    snprintf(js, sizeof(js), "console.log('%sping');", g_click_prefix);
    cef_string_t cef_js = {};
    cef_string_utf8_to_utf16(js, strlen(js), &cef_js);
    f->execute_java_script(f, &cef_js, NULL, 0);
    cef_string_clear(&cef_js);
    f->base.release(&f->base);
    g_ping_sent_ms = wick_now_ms();
}

static void wick_source_fallback(void) {
    if (g_source_done || g_fallback_tried || !g_browser) return;
    g_fallback_tried = 1;
    cef_frame_t* f = g_browser->get_main_frame(g_browser);
    if (!f) return;
    // A visitor per request, tagged with this render, so a reply arriving
    // after the render gave up can't become the next URL's page. Handlers
    // here aren't reference counted, so it is never freed: a few bytes per
    // script-blocked page.
    wick_visitor_t* v = calloc(1, sizeof(wick_visitor_t));
    if (!v) { f->base.release(&f->base); return; }
    init_base(&v->visitor.base, sizeof(cef_string_visitor_t));
    v->visitor.visit = visitor_visit;
    v->gen = g_render_gen;
    f->get_source(f, &v->visitor);
    f->base.release(&f->base);
    for (int i = 0; i < 300 && !g_source_done; i++) {
        cef_do_message_loop_work();
        usleep(10000);
    }
}

static int wick_scripts_blocked(void) {
    if (!g_ping_sent_ms || g_ping_seen || g_fallback_tried ||
        wick_now_ms() - g_ping_sent_ms < 4000) {
        return 0;
    }
    if (++g_ping_strikes < 2) {
        wick_send_ping();  // one more chance: the page may just be busy
        return 0;
    }
    return 1;
}

// ── POST_LOAD_FIXUP for properties CEF resets ─────────────────

static const char* POST_LOAD_FIXUP =
    "(function(){"
    "  var rt={"
    "    OnInstalledReason:{CHROME_UPDATE:'chrome_update',INSTALL:'install',SHARED_MODULE_UPDATE:'shared_module_update',UPDATE:'update'},"
    "    OnRestartRequiredReason:{APP_UPDATE:'app_update',OS_UPDATE:'os_update',PERIODIC:'periodic'},"
    "    PlatformArch:{ARM:'arm',ARM64:'arm64',MIPS:'mips',MIPS64:'mips64',X86_32:'x86-32',X86_64:'x86-64'},"
    "    PlatformOs:{ANDROID:'android',CROS:'cros',LINUX:'linux',MAC:'mac',OPENBSD:'openbsd',WIN:'win'},"
    "    RequestUpdateCheckStatus:{NO_UPDATE:'no_update',THROTTLED:'throttled',UPDATE_AVAILABLE:'update_available'},"
    "    connect:function(){return{onDisconnect:{addListener:function(){}},onMessage:{addListener:function(){}},postMessage:function(){}};},"
    "    sendMessage:function(){},"
    "    id:undefined"
    "  };"
    "  function fix(){"
    "    if(window.chrome&&!window.chrome.runtime)window.chrome.runtime=rt;"
    "    if(window.outerHeight===window.innerHeight){"
    "      try{Object.defineProperty(window,'outerHeight',{get:function(){return window.innerHeight+85;},configurable:true});}catch(e){}"
    "    }"
    "  }"
    "  fix();"
    "  setTimeout(fix,0);"
    "  setTimeout(fix,1);"
    "  setTimeout(fix,10);"
    "  setTimeout(fix,50);"
    "})();";

// ── Load handler ──────────────────────────────────────────────

static int g_nav_count = 0;

static void CEF_CALLBACK on_loading_state_change(
    cef_load_handler_t* self, cef_browser_t* browser,
    int isLoading, int canGoBack, int canGoForward) {
    (void)self; (void)canGoBack; (void)canGoForward;
    if (isLoading && browser) {
        g_nav_count++;
        // A new document: replies to an earlier get_source (tagged with the
        // old generation) are stale from this moment, even if the render
        // loop is inside wick_source_fallback's wait and hasn't noticed the
        // navigation yet. The new page gets its own pings and fallback.
        g_render_gen++;
        g_ping_sent_ms = 0;
        g_fallback_tried = 0;
        g_ping_strikes = 0;
        g_load_done = 0;
        g_source_done = 0;
    }
    if (!isLoading && browser) {
        g_load_done = 1;
    }
}

static void CEF_CALLBACK on_load_start(cef_load_handler_t* self,
    cef_browser_t* browser, cef_frame_t* frame, cef_transition_type_t tt) {
    (void)self; (void)browser; (void)tt;
    if (frame && frame->is_main(frame)) {
        // Stealth patches
        cef_string_t cef_js = {};
        cef_string_utf8_to_utf16(STEALTH_JS, strlen(STEALTH_JS), &cef_js);
        frame->execute_java_script(frame, &cef_js, NULL, 0);
        cef_string_clear(&cef_js);

        // Cookie injection for CAPTCHA retry
        if (g_cookie[0]) {
            char cookie_js[2200];
            snprintf(cookie_js, sizeof(cookie_js),
                "document.cookie='%s; path=/; secure; samesite=lax';", g_cookie);
            cef_string_t cjs = {};
            cef_string_utf8_to_utf16(cookie_js, strlen(cookie_js), &cjs);
            frame->execute_java_script(frame, &cjs, NULL, 0);
            cef_string_clear(&cjs);
        }
    }
}

static void CEF_CALLBACK on_load_end(cef_load_handler_t* self,
    cef_browser_t* browser, cef_frame_t* frame, int httpStatusCode) {
    (void)self; (void)browser; (void)httpStatusCode;
    if (frame && frame->is_main(frame)) {
        cef_string_t cef_js = {};
        cef_string_utf8_to_utf16(POST_LOAD_FIXUP, strlen(POST_LOAD_FIXUP), &cef_js);
        frame->execute_java_script(frame, &cef_js, NULL, 0);
        cef_string_clear(&cef_js);
    }
}

static void CEF_CALLBACK on_load_error(cef_load_handler_t* self,
    cef_browser_t* browser, cef_frame_t* frame,
    cef_errorcode_t errorCode, const cef_string_t* errorText,
    const cef_string_t* failedUrl) {
    (void)self; (void)browser; (void)errorText; (void)failedUrl;
    if (frame && frame->is_main(frame)) {
        fprintf(stderr, "wick-renderer: main frame load error %d\n", errorCode);
        g_load_done = 1;
    }
}

static cef_load_handler_t g_load_handler;

// ── Render handler (OSR 1920x1080) ────────────────────────────

static void CEF_CALLBACK get_view_rect(cef_render_handler_t* self,
    cef_browser_t* browser, cef_rect_t* rect) {
    (void)self; (void)browser;
    rect->x = 0; rect->y = 0; rect->width = 1920; rect->height = 1080;
}

static void CEF_CALLBACK on_paint(cef_render_handler_t* self,
    cef_browser_t* browser, cef_paint_element_type_t type,
    size_t n, const cef_rect_t* d, const void* buf, int w, int h) {
    (void)self;(void)browser;(void)type;(void)n;(void)d;(void)buf;(void)w;(void)h;
}

static int CEF_CALLBACK get_screen_info(cef_render_handler_t* self,
    cef_browser_t* browser, cef_screen_info_t* info) {
    (void)self; (void)browser; (void)info; return 0;
}

static cef_render_handler_t g_render_handler;

// ── Life span handler ─────────────────────────────────────────

static void CEF_CALLBACK on_after_created(cef_life_span_handler_t* self,
    cef_browser_t* browser) {
    (void)self; g_browser = browser;
    // Before the first navigation; each load sets it again (see
    // render_url_smart), since DevTools messages are asynchronous.
    wick_apply_ua_override(browser);
}
static int CEF_CALLBACK do_close(cef_life_span_handler_t* self,
    cef_browser_t* browser) {
    (void)self; (void)browser; return 0;
}
static void CEF_CALLBACK on_before_close(cef_life_span_handler_t* self,
    cef_browser_t* browser) {
    (void)self; (void)browser;
}

static cef_life_span_handler_t g_life_span_handler;

// ── Client ────────────────────────────────────────────────────

static cef_life_span_handler_t* CEF_CALLBACK get_life_span_handler(cef_client_t* s) {
    (void)s; return &g_life_span_handler;
}
static cef_load_handler_t* CEF_CALLBACK get_load_handler(cef_client_t* s) {
    (void)s; return &g_load_handler;
}
static cef_render_handler_t* CEF_CALLBACK get_render_handler(cef_client_t* s) {
    (void)s; return &g_render_handler;
}
static cef_display_handler_t* CEF_CALLBACK get_display_handler(cef_client_t* s) {
    (void)s; return &g_display_handler;
}

static cef_client_t g_client;

// ── Render a URL with smart content polling ───────────────────

static void render_url_smart(const char* url) {
    g_load_done = 0;
    g_source_done = 0;
    g_click_x = -1;
    g_click_y = -1;
    g_clicked = 0;
    free(g_html);
    g_html = NULL;
    g_html_len = 0;

    cef_frame_t* frame = g_browser->get_main_frame(g_browser);
    if (!frame) return;

    wick_apply_ua_override(g_browser);
    cef_string_t cef_url = {};
    cef_string_utf8_to_utf16(url, strlen(url), &cef_url);
    frame->load_url(frame, &cef_url);
    cef_string_clear(&cef_url);

    int post_load_ms = 0;
    const int tick_ms = 50;
    int poll_injected = 0;
    g_ping_sent_ms = 0;
    g_fallback_tried = 0;
    g_render_gen++;
    g_ping_strikes = 0;
    int last_nav = g_nav_count;
    int total_ms = 0;
    // Selector mode needs longer outer caps than smart-stability mode: the
    // inner JS poller's own timeout is 20s when waiting on a selector, so
    // the post-load and absolute caps need to clear that.
    const int post_load_cap = g_selector[0] ? 30000 : 12000;
    const int total_cap = g_selector[0] ? 60000 : 45000;

    while (!g_source_done) {
        cef_do_message_loop_work();
        usleep(tick_ms * 1000);
        if (wick_scripts_blocked()) {
            wick_source_fallback();
            if (g_source_done) break;
        }
        total_ms += tick_ms;

        // Detect page reload (AWS WAF, DataDome, etc.)
        if (g_nav_count != last_nav) {
            last_nav = g_nav_count;
            post_load_ms = 0;
            poll_injected = 0;
        }
        if (total_ms >= total_cap) {
            // Absolute timeout — force dump whatever is in the DOM
            if (g_browser && !g_source_done) {
                cef_frame_t* f = g_browser->get_main_frame(g_browser);
                if (f) {
                    char js[1024];
                    snprintf(js, sizeof(js),
                        "console.log('%s'+" DUMP_EXPR ");",
                        g_marker);
                    cef_string_t cef_js = {};
                    cef_string_utf8_to_utf16(js, strlen(js), &cef_js);
                    f->execute_java_script(f, &cef_js, NULL, 0);
                    cef_string_clear(&cef_js);
                }
                for (int i = 0; i < 100 && !g_source_done; i++) {
                    cef_do_message_loop_work();
                    usleep(10000);
                }
                wick_source_fallback();
            }
            break;
        }

        if (g_load_done) {
            post_load_ms += tick_ms;

            // Inject content poller. When g_selector is set, also gate
            // completion on the selector existing in the DOM — so SPAs
            // that lazy-load timelines/feeds dump only after the
            // requested content has actually appeared.
            //
            // Also refuses to count the page as stable while a Cloudflare
            // "Just a moment" / "Performing security verification"
            // interstitial is visible: that page is text-stable within a
            // second, so without this guard the renderer captures it
            // before the post-verification redirect lands. The cap
            // stretches to 30s on Cloudflare to give the challenge time
            // to clear; on other pages it stays at 8s (or 20s with a
            // selector).
            if (!poll_injected && g_browser) {
                cef_frame_t* f = g_browser->get_main_frame(g_browser);
                if (f) {
                    char js[2900];
                    snprintf(js, sizeof(js),
                        "(function(){"
                        "var sel=%s%s%s;"
                        "var last=0,stable=0,t=0;"
                        "var iv=setInterval(function(){"
                        "  var body=document.body;"
                        "  var bt=body?body.innerText:'';"
                        "  var len=bt.length;"
                        "  var blt=bt.toLowerCase();"
                        "  var isCF=blt.indexOf('performing security verification')>=0||"
                        "           blt.indexOf('checking your browser')>=0;"
                        "  t+=300;"
                        "  if(isCF){stable=0;last=len;}"
                        "  else if(len>500&&len===last){stable+=300;}"
                        "  else{stable=0;last=len;}"
                        "  var hit=sel?!!document.querySelector(sel):true;"
                        "  var stableHit=!isCF&&len>500&&stable>=1000&&hit;"
                        "  var cap=isCF?30000:(sel?20000:8000);"
                        "  if(stableHit||t>=cap){"
                        "    clearInterval(iv);"
                        "    console.log('%s'+" DUMP_EXPR ");"
                        "  }"
                        "},300);"
                        "})();",
                        g_selector[0] ? "'" : "",
                        g_selector[0] ? g_selector : "null",
                        g_selector[0] ? "'" : "",
                        g_marker);
                    cef_string_t cef_js = {};
                    cef_string_utf8_to_utf16(js, strlen(js), &cef_js);
                    f->execute_java_script(f, &cef_js, NULL, 0);
                    cef_string_clear(&cef_js);
                }
                wick_send_ping();
                poll_injected = 1;
            }

            // CAPTCHA detection at 2s
            if (post_load_ms >= 2000 && !g_clicked && g_click_x == -1 && g_browser) {
                cef_frame_t* f = g_browser->get_main_frame(g_browser);
                if (f) {
                    char js[512];
                    snprintf(js, sizeof(js),
                        "(function(){"
                        "var f=document.querySelector("
                        "'iframe[src*=\"challenges.cloudflare.com\"],"
                        "iframe[src*=\"captcha-delivery.com\"],"
                        "iframe[src*=\"recaptcha\"],"
                        "iframe[src*=\"hcaptcha\"]');"
                        "if(f){"
                        "  var r=f.getBoundingClientRect();"
                        "  if(r.width>0){"
                        "    console.log('%s'+"
                        "      Math.round(r.x+r.width/2)+','+"
                        "      Math.round(r.y+r.height/2));"
                        "  }"
                        "}"
                        "})();", g_click_prefix);
                    cef_string_t cef_js = {};
                    cef_string_utf8_to_utf16(js, strlen(js), &cef_js);
                    f->execute_java_script(f, &cef_js, NULL, 0);
                    cef_string_clear(&cef_js);
                }
            }

            // Auto-click CAPTCHA
            if (g_click_x >= 0 && !g_clicked && g_browser) {
                cef_browser_host_t* host = g_browser->get_host(g_browser);
                if (host) {
                    cef_mouse_event_t mouse = {};
                    mouse.x = g_click_x;
                    mouse.y = g_click_y;
                    host->send_mouse_move_event(host, &mouse, 0);
                    cef_do_message_loop_work();
                    usleep(100000);
                    host->send_mouse_click_event(host, &mouse, MBT_LEFT, 0, 1);
                    cef_do_message_loop_work();
                    usleep(50000);
                    host->send_mouse_click_event(host, &mouse, MBT_LEFT, 1, 1);
                    g_clicked = 1;
                    post_load_ms = 0;
                    g_load_done = 0;
                    poll_injected = 0;
                    g_ping_sent_ms = 0;
                    g_fallback_tried = 0;
                    g_render_gen++;
                    g_ping_strikes = 0;
                }
            }

            // Safety timeout
            if (post_load_ms >= post_load_cap && !g_source_done) {
                if (g_browser) {
                    cef_frame_t* f = g_browser->get_main_frame(g_browser);
                    if (f) {
                        char js[1024];
                        snprintf(js, sizeof(js),
                            "console.log('%s'+" DUMP_EXPR ");",
                            g_marker);
                        cef_string_t cef_js = {};
                        cef_string_utf8_to_utf16(js, strlen(js), &cef_js);
                        f->execute_java_script(f, &cef_js, NULL, 0);
                        cef_string_clear(&cef_js);
                    }
                }
                for (int i = 0; i < 100 && !g_source_done; i++) {
                    cef_do_message_loop_work();
                    usleep(10000);
                }
                wick_source_fallback();
                break;
            }
        }
    }
}

// ── Main ──────────────────────────────────────────────────────

int main(int argc, char* argv[]) {
    init_marker();

    char exe_buf[4096];
    uint32_t exe_buf_size = sizeof(exe_buf);
    if (_NSGetExecutablePath(exe_buf, &exe_buf_size) != 0) {
        fprintf(stderr, "wick-renderer: executable path too long\n");
        return 1;
    }

    // macOS: no --disable-gpu (Metal provides WebGL), no --single-process
    // (use helper for stealth injection at V8 context creation)
    // --use-mock-keychain: Chromium encrypts its cookie store with a key it
    // keeps in the login keychain, and macOS asks for the user's password
    // whenever a differently signed renderer (every renderer update) reads
    // it. Nobody sees that dialog when Wick runs as an MCP server, so the
    // render hangs. A mock keychain keeps the key out of the keychain; the
    // cookie store under ~/.wick/cef-cache is the user's own either way.
    int new_argc = argc + 3;
    char** new_argv = malloc(sizeof(char*) * (new_argc + 1));
    for (int i = 0; i < argc; i++) new_argv[i] = argv[i];
    new_argv[argc] = "--no-sandbox";
    new_argv[argc + 1] = "--disable-gpu-compositing";
    new_argv[argc + 2] = "--use-mock-keychain";
    new_argv[new_argc] = NULL;

    cef_api_hash(CEF_API_VERSION, 0);

    cef_main_args_t main_args = { .argc = new_argc, .argv = new_argv };
    int exit_code = cef_execute_process(&main_args, NULL, NULL);
    if (exit_code >= 0) {
        free(new_argv);
        return exit_code;
    }

    // Parse arguments
    int one_shot = 0;
    const char* url_arg = NULL;
    for (int i = 1; i < argc; i++) {
        if (strcmp(argv[i], "--cookie") == 0 && i + 1 < argc) {
            snprintf(g_cookie, sizeof(g_cookie), "%s", argv[++i]);
        } else if (argv[i][0] != '-') {
            url_arg = argv[i];
            one_shot = 1;
        }
    }

    @autoreleasepool {
        [NSApplication sharedApplication];
        [NSApp setActivationPolicy:NSApplicationActivationPolicyAccessory];
    }

    // Initialize handlers

    init_base(&g_display_handler.base, sizeof(cef_display_handler_t));
    g_display_handler.on_console_message = on_console_message;

    init_base(&g_load_handler.base, sizeof(cef_load_handler_t));
    g_load_handler.on_loading_state_change = on_loading_state_change;
    g_load_handler.on_load_start = on_load_start;
    g_load_handler.on_load_end = on_load_end;
    g_load_handler.on_load_error = on_load_error;

    init_base(&g_render_handler.base, sizeof(cef_render_handler_t));
    g_render_handler.get_view_rect = get_view_rect;
    g_render_handler.on_paint = on_paint;
    g_render_handler.get_screen_info = get_screen_info;

    init_base(&g_life_span_handler.base, sizeof(cef_life_span_handler_t));
    g_life_span_handler.on_after_created = on_after_created;
    g_life_span_handler.do_close = do_close;
    g_life_span_handler.on_before_close = on_before_close;

    init_base(&g_client.base, sizeof(cef_client_t));
    g_client.get_life_span_handler = get_life_span_handler;
    g_client.get_load_handler = get_load_handler;
    g_client.get_render_handler = get_render_handler;
    g_client.get_display_handler = get_display_handler;

    // CEF settings
    cef_settings_t settings = {};
    settings.size = sizeof(cef_settings_t);
    settings.windowless_rendering_enabled = 1;
    settings.no_sandbox = 1;
    settings.log_severity = LOGSEVERITY_ERROR;
    settings.persist_session_cookies = 1;

    char* exe_dir = dirname(exe_buf);
    char fw_dir[4096];
    snprintf(fw_dir, sizeof(fw_dir), "%s/../Frameworks/Chromium Embedded Framework.framework", exe_dir);
    cef_string_utf8_to_utf16(fw_dir, strlen(fw_dir), &settings.framework_dir_path);

    // Use helper for multi-process (stealth patches at V8 context creation)
    char helper_path[4096];
    snprintf(helper_path, sizeof(helper_path),
             "%s/../Frameworks/wick Helper.app/Contents/MacOS/wick Helper", exe_dir);
    char helper_real[4096];
    if (realpath(helper_path, helper_real)) {
        cef_string_utf8_to_utf16(helper_real, strlen(helper_real), &settings.browser_subprocess_path);
    }

    char bundle_path[4096];
    snprintf(bundle_path, sizeof(bundle_path), "%s/../..", exe_dir);
    char bundle_real[4096];
    if (realpath(bundle_path, bundle_real)) {
        cef_string_utf8_to_utf16(bundle_real, strlen(bundle_real), &settings.main_bundle_path);
    }

    char cache_path[4096];
    snprintf(cache_path, sizeof(cache_path), "%s/.wick/cef-cache",
             getenv("HOME") ? getenv("HOME") : "/tmp");
    cef_string_utf8_to_utf16(cache_path, strlen(cache_path), &settings.root_cache_path);

    // Profile cache path — required for cookie persistence (AWS WAF, etc.)
    char profile_path[4096];
    snprintf(profile_path, sizeof(profile_path), "%s/.wick/cef-cache/Default",
             getenv("HOME") ? getenv("HOME") : "/tmp");
    cef_string_utf8_to_utf16(profile_path, strlen(profile_path), &settings.cache_path);

    if (!cef_initialize(&main_args, &settings, NULL, NULL)) {
        fprintf(stderr, "wick-renderer: cef_initialize failed\n");
        return 1;
    }

    cef_window_info_t window_info = {};
    window_info.size = sizeof(cef_window_info_t);
    window_info.windowless_rendering_enabled = 1;
    window_info.hidden = 1;

    cef_browser_settings_t browser_settings = {};
    browser_settings.size = sizeof(cef_browser_settings_t);
    browser_settings.windowless_frame_rate = 1;

    const char* initial_url = one_shot ? url_arg : "about:blank";
    cef_string_t cef_url = {};
    cef_string_utf8_to_utf16(initial_url, strlen(initial_url), &cef_url);

    cef_browser_host_create_browser_sync(
        &window_info, &g_client, &cef_url, &browser_settings, NULL, NULL);
    cef_string_clear(&cef_url);

    if (one_shot) {
        // Smart content polling — waits for SPA hydration
        int post_load_ms = 0;
        const int tick_ms = 50;
        int poll_injected = 0;
        g_ping_sent_ms = 0;
        g_fallback_tried = 0;
        g_render_gen++;
        g_ping_strikes = 0;

        while (!g_source_done) {
            cef_do_message_loop_work();
            usleep(tick_ms * 1000);
            if (wick_scripts_blocked()) {
                wick_source_fallback();
                if (g_source_done) break;
            }

            if (g_load_done) {
                post_load_ms += tick_ms;

                if (!poll_injected && g_browser) {
                    cef_frame_t* f = g_browser->get_main_frame(g_browser);
                    if (f) {
                        // One-shot mode poller. Mirrors the daemon
                        // poller's Cloudflare-aware logic — see daemon
                        // injection above for rationale.
                        char js[1900];
                        snprintf(js, sizeof(js),
                            "(function(){"
                            "var last=0,stable=0,t=0;"
                            "var iv=setInterval(function(){"
                            "  var body=document.body;"
                            "  var bt=body?body.innerText:'';"
                            "  var len=bt.length;"
                            "  var blt=bt.toLowerCase();"
                            "  var isCF=blt.indexOf('performing security verification')>=0||"
                            "           blt.indexOf('checking your browser')>=0;"
                            "  t+=300;"
                            "  if(isCF){stable=0;last=len;}"
                            "  else if(len>500&&len===last){stable+=300;}"
                            "  else{stable=0;last=len;}"
                            "  var stableHit=!isCF&&len>500&&stable>=1000;"
                            "  var cap=isCF?30000:8000;"
                            "  if(stableHit||t>=cap){"
                            "    clearInterval(iv);"
                            "    console.log('%s'+" DUMP_EXPR ");"
                            "  }"
                            "},300);"
                            "})();", g_marker);
                        cef_string_t cef_js = {};
                        cef_string_utf8_to_utf16(js, strlen(js), &cef_js);
                        f->execute_java_script(f, &cef_js, NULL, 0);
                        cef_string_clear(&cef_js);
                    }
                    wick_send_ping();
                    poll_injected = 1;
                }

                if (post_load_ms >= 12000 && !g_source_done) {
                    if (g_browser) {
                        cef_frame_t* f = g_browser->get_main_frame(g_browser);
                        if (f) {
                            char js[1024];
                            snprintf(js, sizeof(js),
                                "console.log('%s'+" DUMP_EXPR ");",
                                g_marker);
                            cef_string_t cef_js = {};
                            cef_string_utf8_to_utf16(js, strlen(js), &cef_js);
                            f->execute_java_script(f, &cef_js, NULL, 0);
                            cef_string_clear(&cef_js);
                        }
                    }
                    for (int i = 0; i < 100 && !g_source_done; i++) {
                        cef_do_message_loop_work();
                        usleep(10000);
                    }
                    wick_source_fallback();
                    break;
                }
            }
        }

        // Output to stdout
        if (g_html && g_html_len > 0) {
            fwrite(g_html, 1, g_html_len, stdout);
        }
        fflush(stdout);

        cef_shutdown();
        free(new_argv);
        return 0;
    }

    // ── Persistent daemon mode ────────────────────────────────
    while (!g_browser) {
        cef_do_message_loop_work();
        usleep(10000);
    }

    char line[8192];
    while (fgets(line, sizeof(line), stdin)) {
        size_t len = strlen(line);
        while (len > 0 && (line[len-1] == '\n' || line[len-1] == '\r'))
            line[--len] = '\0';
        if (len == 0) break;

        // Protocol: "URL" or "URL\tSELECTOR" — tab separates the optional
        // selector. Backward-compatible with the URL-only callers.
        g_selector[0] = '\0';
        char* tab = strchr(line, '\t');
        if (tab) {
            *tab = '\0';
            const char* sel = tab + 1;
            // Skip any leading whitespace on the selector.
            while (*sel == ' ' || *sel == '\t') sel++;
            // Strip single quotes and backslashes — we splice this into a
            // JS '...' literal, so quote/backslash injection would break
            // the poller. Conservative: drop unsafe chars rather than
            // attempt JS escaping.
            char* dst = g_selector;
            size_t dst_cap = sizeof(g_selector) - 1;
            for (; *sel && (size_t)(dst - g_selector) < dst_cap; sel++) {
                if (*sel == '\'' || *sel == '\\') continue;
                *dst++ = *sel;
            }
            *dst = '\0';
        }

        render_url_smart(line);

        fprintf(stdout, "%zu\n", g_html_len);
        if (g_html && g_html_len > 0) {
            fwrite(g_html, 1, g_html_len, stdout);
        }
        fflush(stdout);
    }

    cef_shutdown();
    free(new_argv);
    return 0;
}
