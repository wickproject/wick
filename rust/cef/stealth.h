static const char* STEALTH_JS =
    // ── Helper: make spoofed functions look native ────────────
    // Anti-spoofing detectors check toString() for [native code].
    // This wrapper makes our functions return the native signature.
    "(function() {"
    "  var nativeFn = Function.prototype.toString;"
    "  var fakeNatives = new WeakSet();"
    "  window.__markNative = function(fn) { fakeNatives.add(fn); return fn; };"
    "  Function.prototype.toString = function() {"
    "    if (fakeNatives.has(this)) return 'function ' + (this.name || '') + '() { [native code] }';"
    "    return nativeFn.call(this);"
    "  };"
    "  __markNative(Function.prototype.toString);"
    "})();"

    // ── 1. chrome.runtime (Cloudflare's primary check) ────────
    // chrome.runtime: handled by POST_LOAD_FIXUP in renderer_linux.c
    // CEF replaces window.chrome via V8 bindings after OnContextCreated,
    // so we can't set it here. The fixup script in on_load_end + setTimeout
    // adds it after CEF's init completes.
    "if (!window.chrome) window.chrome = {};"

    // ── 2. chrome.app (secondary Cloudflare/BotD check) ───────
    "if (!window.chrome.app) {"
    "  window.chrome.app = {"
    "    isInstalled: false,"
    "    InstallState: {DISABLED:'disabled',INSTALLED:'installed',NOT_INSTALLED:'not_installed'},"
    "    RunningState: {CANNOT_RUN:'cannot_run',READY_TO_RUN:'ready_to_run',RUNNING:'running'},"
    "    getDetails: __markNative(function getDetails() { return null; }),"
    "    getIsInstalled: __markNative(function getIsInstalled() { return false; }),"
    "    runningState: __markNative(function runningState() { return 'cannot_run'; })"
    "  };"
    "}"

    // ── 3. navigator.plugins (Cloudflare, Akamai) ─────────────
    "Object.defineProperty(navigator, 'plugins', {"
    "  get: __markNative(function plugins() {"
    "    var p = ["
    "      {name:'Chrome PDF Plugin',filename:'internal-pdf-viewer',description:'Portable Document Format',length:1,0:{type:'application/x-google-chrome-pdf',suffixes:'pdf',description:'Portable Document Format',enabledPlugin:null}},"
    "      {name:'Chrome PDF Viewer',filename:'mhjfbmdgcfjbbpaeojofohoefgiehjai',description:'',length:1,0:{type:'application/pdf',suffixes:'pdf',description:'',enabledPlugin:null}},"
    "      {name:'Native Client',filename:'internal-nacl-plugin',description:'',length:2,0:{type:'application/x-nacl',suffixes:'',description:'Native Client Executable',enabledPlugin:null},1:{type:'application/x-pnacl',suffixes:'',description:'Portable Native Client Executable',enabledPlugin:null}}"
    "    ];"
    "    p.item = function(i) { return this[i] || null; };"
    "    p.namedItem = function(n) { for(var i=0;i<this.length;i++) if(this[i].name===n) return this[i]; return null; };"
    "    p.refresh = function() {};"
    "    return p;"
    "  }),"
    "  configurable: false"
    "});"

    // ── 4. navigator.mimeTypes ────────────────────────────────
    "Object.defineProperty(navigator, 'mimeTypes', {"
    "  get: __markNative(function mimeTypes() {"
    "    var m = ["
    "      {type:'application/pdf',suffixes:'pdf',description:'',enabledPlugin:{name:'Chrome PDF Viewer'}},"
    "      {type:'application/x-google-chrome-pdf',suffixes:'pdf',description:'Portable Document Format',enabledPlugin:{name:'Chrome PDF Plugin'}},"
    "      {type:'application/x-nacl',suffixes:'',description:'Native Client Executable',enabledPlugin:{name:'Native Client'}},"
    "      {type:'application/x-pnacl',suffixes:'',description:'Portable Native Client Executable',enabledPlugin:{name:'Native Client'}}"
    "    ];"
    "    m.item = function(i) { return this[i] || null; };"
    "    m.namedItem = function(n) { for(var i=0;i<this.length;i++) if(this[i].type===n) return this[i]; return null; };"
    "    return m;"
    "  }),"
    "  configurable: false"
    "});"

    // ── 5. chrome.csi / chrome.loadTimes (legacy APIs) ────────
    "window.chrome.csi = __markNative(function csi() {"
    "  return {startE:Date.now(),onloadT:Date.now(),pageT:Date.now()/1000,tran:15};"
    "});"
    "window.chrome.loadTimes = __markNative(function loadTimes() {"
    "  return {"
    "    get requestTime(){return Date.now()/1000},"
    "    get startLoadTime(){return Date.now()/1000},"
    "    get commitLoadTime(){return Date.now()/1000},"
    "    get finishDocumentLoadTime(){return Date.now()/1000},"
    "    get finishLoadTime(){return Date.now()/1000},"
    "    get firstPaintTime(){return Date.now()/1000},"
    "    get firstPaintAfterLoadTime(){return 0},"
    "    get navigationType(){return 'Other'},"
    "    get wasFetchedViaSpdy(){return true},"
    "    get wasNpnNegotiated(){return true},"
    "    get npnNegotiatedProtocol(){return 'h2'},"
    "    get wasAlternateProtocolAvailable(){return false},"
    "    get connectionInfo(){return 'h2'}"
    "  };"
    "});"

    // ── 6. Permissions API consistency ────────────────────────
    "(function() {"
    "  var origQuery = navigator.permissions && navigator.permissions.query;"
    "  if (origQuery) {"
    "    navigator.permissions.query = __markNative(function query(desc) {"
    "      if (desc && desc.name === 'notifications') {"
    "        return Promise.resolve({state: Notification.permission, onchange: null});"
    "      }"
    "      return origQuery.apply(this, arguments);"
    "    });"
    "  }"
    "})();"

    // ── 7. navigator.webdriver = false ────────────────────────
    "Object.defineProperty(navigator, 'webdriver', {"
    "  get: __markNative(function webdriver() { return false; }),"
    "  configurable: false"
    "});"

    // ── 8. navigator.connection.rtt (BotD headless check) ─────
    // Headless Chrome reports rtt=0. Real Chrome reports non-zero.
    "(function() {"
    "  if (navigator.connection) {"
    "    var orig = navigator.connection;"
    "    if (orig.rtt === 0) {"
    "      Object.defineProperty(orig, 'rtt', {get: function() { return 100; }, configurable: false});"
    "    }"
    "  }"
    "})();"

    // ── 9. Remove CEF-specific globals (BotD checks these) ───
    "delete window.RunPerfTest;"
    "delete window.CefSharp;"
    "delete window.domAutomation;"
    "delete window.domAutomationController;"

    // ── 10. WebGL vendor/renderer spoofing ────────────────────
    // SwiftShader (software renderer) is an instant headless flag.
    // Spoof getParameter for UNMASKED_VENDOR/RENDERER constants.
    "(function() {"
    "  var origGetParam = WebGLRenderingContext.prototype.getParameter;"
    "  WebGLRenderingContext.prototype.getParameter = function(param) {"
    "    if (param === 37445) return 'Intel Inc.';"       // UNMASKED_VENDOR_WEBGL
    "    if (param === 37446) return 'Intel Iris OpenGL Engine';"  // UNMASKED_RENDERER_WEBGL
    "    return origGetParam.call(this, param);"
    "  };"
    "  __markNative(WebGLRenderingContext.prototype.getParameter);"
    "  if (typeof WebGL2RenderingContext !== 'undefined') {"
    "    var origGetParam2 = WebGL2RenderingContext.prototype.getParameter;"
    "    WebGL2RenderingContext.prototype.getParameter = function(param) {"
    "      if (param === 37445) return 'Intel Inc.';"
    "      if (param === 37446) return 'Intel Iris OpenGL Engine';"
    "      return origGetParam2.call(this, param);"
    "    };"
    "    __markNative(WebGL2RenderingContext.prototype.getParameter);"
    "  }"
    "})();"

    // ── 11. Window/screen dimensions for offscreen mode ───────
    "if (window.outerWidth === 0) {"
    "  Object.defineProperty(window, 'outerWidth', {get: function() { return 1920; }, configurable: false});"
    "  Object.defineProperty(window, 'outerHeight', {get: function() { return 1080; }, configurable: false});"
    "}"
    "if (window.innerWidth === 0) {"
    "  Object.defineProperty(window, 'innerWidth', {get: function() { return 1920; }, configurable: false});"
    "  Object.defineProperty(window, 'innerHeight', {get: function() { return 1080; }, configurable: false});"
    "}"

    // ── 12. navigator.languages (BotD checks empty) ──────────
    "if (!navigator.languages || navigator.languages.length === 0) {"
    "  Object.defineProperty(navigator, 'languages', {"
    "    get: function() { return ['en-US', 'en']; },"
    "    configurable: false"
    "  });"
    "}"

    // ── 13. navigator.deviceMemory (should be > 0) ───────────
    "if (!navigator.deviceMemory || navigator.deviceMemory === 0) {"
    "  Object.defineProperty(navigator, 'deviceMemory', {"
    "    get: function() { return 8; },"
    "    configurable: false"
    "  });"
    "}"

    // ── 14. iframe.contentWindow consistency ──────────────────
    // Ensure srcdoc iframes have consistent chrome/self properties
    "(function() {"
    "  var origCreate = document.createElement;"
    "  // No override needed if contentWindow already works correctly."
    "  // CEF multi-process mode handles this natively."
    "})();"

    // ── 15. Notification.permission override ──────────────────
    // CEF may report 'denied' or throw. Override to 'default' (consistent
    // with permissions.query returning 'prompt' from patch #6).
    "(function() {"
    "  try {"
    "    if (typeof Notification === 'undefined') {"
    "      window.Notification = {permission: 'default'};"
    "    } else if (Notification.permission === 'denied') {"
    "      Object.defineProperty(Notification, 'permission', {"
    "        get: function() { return 'default'; }, configurable: false"
    "      });"
    "    }"
    "  } catch(e) {}"
    "})();"

    // ── 16. navigator.productSub (BotD checks this) ────────
    // Must be '20030107' for Chrome/Safari/Opera
    "(function() {"
    "  if (navigator.productSub !== '20030107') {"
    "    Object.defineProperty(navigator, 'productSub', {"
    "      get: function() { return '20030107'; }, configurable: false"
    "    });"
    "  }"
    "})();"

    // ── 17. navigator.plugins instanceof PluginArray ────────
    // BotD checks that plugins has correct prototype chain.
    // Our fake from #3 returns a plain array. Fix the prototype.
    "(function() {"
    "  try {"
    "    var desc = Object.getOwnPropertyDescriptor(navigator, 'plugins');"
    "    if (desc && desc.get) {"
    "      var origGet = desc.get;"
    "      Object.defineProperty(navigator, 'plugins', {"
    "        get: function() {"
    "          var p = origGet.call(this);"
    "          if (p && !(p instanceof PluginArray)) {"
    "            Object.setPrototypeOf(p, PluginArray.prototype);"
    "          }"
    "          return p;"
    "        }, configurable: false"
    "      });"
    "    }"
    "  } catch(e) {}"
    "})();"

    // ── 18. screen/window consistency for OSR ───────────────
    // Ensure screen dimensions match window dimensions
    "(function() {"
    "  if (screen.width === 0 || screen.height === 0) {"
    "    Object.defineProperty(screen, 'width', {get: function(){return 1920;}, configurable:true});"
    "    Object.defineProperty(screen, 'height', {get: function(){return 1080;}, configurable:true});"
    "    Object.defineProperty(screen, 'availWidth', {get: function(){return 1920;}, configurable:true});"
    "    Object.defineProperty(screen, 'availHeight', {get: function(){return 1040;}, configurable:true});"
    "    Object.defineProperty(screen, 'colorDepth', {get: function(){return 24;}, configurable:true});"
    "    Object.defineProperty(screen, 'pixelDepth', {get: function(){return 24;}, configurable:true});"
    "  }"
    "})();"

    // ── 19. Broken image dimensions (headless returns 0x0) ──
    // Real Chrome returns 16x16 for broken images. Override prototype.
    "(function() {"
    "  Object.defineProperty(HTMLImageElement.prototype, 'naturalWidth', {"
    "    get: function() {"
    "      var w = this.getAttribute('data-natural-width');"
    "      if (w) return parseInt(w);"
    "      return this.complete && this.src ? 16 : 0;"
    "    }, configurable: false"
    "  });"
    "  Object.defineProperty(HTMLImageElement.prototype, 'naturalHeight', {"
    "    get: function() {"
    "      var h = this.getAttribute('data-natural-height');"
    "      if (h) return parseInt(h);"
    "      return this.complete && this.src ? 16 : 0;"
    "    }, configurable: false"
    "  });"
    "})();"

    // ── 20. Remove any leftover automation globals ──────────
    "delete window._phantom;"
    "delete window.__nightmare;"
    "delete window._selenium;"
    "delete window.callPhantom;"
    "delete window._Recaptcha;"
    "delete window.emit;"
    "delete window.spawn;"
    "delete window.Buffer;"

    // ── 21. Timezone consistency with IP geolocation ─────────
    // Server timezone (Europe/Berlin) leaks via Intl.DateTimeFormat.
    // Override to match the residential IP's location.
    // Read WICK_TZ env var, default to America/Denver (US Mountain).
    "(function() {"
    "  var tz = 'America/Denver';" // TODO: derive from IP geolocation
    "  var origDTF = Intl.DateTimeFormat;"
    "  Intl.DateTimeFormat = function(locale, opts) {"
    "    opts = opts || {};"
    "    if (!opts.timeZone) opts.timeZone = tz;"
    "    return new origDTF(locale, opts);"
    "  };"
    "  Intl.DateTimeFormat.prototype = origDTF.prototype;"
    "  Intl.DateTimeFormat.supportedLocalesOf = origDTF.supportedLocalesOf;"
    "})();"

    // ── 22. outerWidth/outerHeight offset ──────────────────────
    // Real Chrome: outerHeight = innerHeight + ~85px (toolbar/titlebar)
    // OSR mode: both are identical, which is a headless signal.
    "if (window.outerHeight === window.innerHeight) {"
    "  Object.defineProperty(window, 'outerHeight', {"
    "    get: function() { return window.innerHeight + 85; },"
    "    configurable: false"
    "  });"
    "}"

    // ── Cleanup ──────────────────────────────────────────────
    "delete window.__markNative;"
;

// ── User agent and client hints ──────────────────────────────
// CEF reports itself as Chromium: its client hints list only the
// "Chromium" brand, while its user agent says Chrome. A real Chrome also
// lists "Google Chrome", with Chromium's GREASE brand. This sets the
// metadata of a regular Chrome of the runtime's version on the browser,
// over the DevTools protocol, so the user agent, the sec-ch-ua* headers and
// navigator.userAgentData agree with each other and with real Chrome. The
// brand rules mirror engine.rs (brand_entries), from Chromium's
// user_agent_utils.cc.

#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <unistd.h>
#include "include/capi/cef_app_capi.h"
#include "include/capi/cef_browser_capi.h"
#include "include/capi/cef_devtools_message_observer_capi.h"
#include "include/capi/cef_registration_capi.h"
#include "include/cef_version_info.h"
#ifdef __APPLE__
#include <sys/sysctl.h>
#else
#include <sys/utsname.h>
#endif

// The three brands in Chrome's order, as a JSON array: with major versions,
// or with `full` (the full version) for the full version list.
static void wick_brand_json(char* out, size_t cap, int major, const char* full) {
    static const char* chars[11] = {" ", "(", ":", "-", ".", "/", ")", ";", "=", "?", "_"};
    static const char* greases[3] = {"8", "99", "24"};
    static const int orders[6][3] = {{0, 1, 2}, {0, 2, 1}, {1, 0, 2}, {1, 2, 0}, {2, 0, 1}, {2, 1, 0}};
    char slots[3][96];
    const int* order = orders[major % 6];
    const char* gver = greases[major % 3];
    char gfull[16];
    snprintf(gfull, sizeof(gfull), "%s.0.0.0", gver);
    char majs[16];
    snprintf(majs, sizeof(majs), "%d", major);
    snprintf(slots[order[0]], sizeof(slots[0]), "{\"brand\":\"Not%sA%sBrand\",\"version\":\"%s\"}",
             chars[major % 11], chars[(major + 1) % 11], full ? gfull : gver);
    snprintf(slots[order[1]], sizeof(slots[0]), "{\"brand\":\"Chromium\",\"version\":\"%s\"}",
             full ? full : majs);
    snprintf(slots[order[2]], sizeof(slots[0]), "{\"brand\":\"Google Chrome\",\"version\":\"%s\"}",
             full ? full : majs);
    snprintf(out, cap, "[%s,%s,%s]", slots[0], slots[1], slots[2]);
}

// The OS version Chrome reports, as x.y.z: macOS's product version, or on
// Linux the kernel's (what Chromium's SysInfo returns there).
static void wick_platform_version(char* out, size_t cap) {
    out[0] = 0;
    int a = 0, b = 0, c = 0;
#ifdef __APPLE__
    char v[32] = {0};
    size_t len = sizeof(v) - 1;
    if (sysctlbyname("kern.osproductversion", v, &len, NULL, 0) != 0) return;
    sscanf(v, "%d.%d.%d", &a, &b, &c);
#else
    struct utsname u;
    if (uname(&u) != 0) return;
    sscanf(u.release, "%d.%d.%d", &a, &b, &c);
#endif
    snprintf(out, cap, "%d.%d.%d", a, b, c);
}

// The override's JSON params (without braces' outer message), built once.
static char g_wick_ua_params[1800];

static void wick_build_ua_params(void) {
    if (g_wick_ua_params[0]) return;
    int major = cef_version_info(4);
    char full[48];
    snprintf(full, sizeof(full), "%d.%d.%d.%d", major, cef_version_info(5),
             cef_version_info(6), cef_version_info(7));
    char brands[400], full_list[400], pv[32];
    wick_brand_json(brands, sizeof(brands), major, NULL);
    wick_brand_json(full_list, sizeof(full_list), major, full);
    wick_platform_version(pv, sizeof(pv));
#ifdef __APPLE__
    const char* ua_os = "Macintosh; Intel Mac OS X 10_15_7";
    const char* nav_platform = "MacIntel";
    const char* platform = "macOS";
#else
    const char* ua_os = "X11; Linux x86_64";
#if defined(__aarch64__)
    const char* nav_platform = "Linux aarch64";
#else
    const char* nav_platform = "Linux x86_64";
#endif
    const char* platform = "Linux";
#endif
#if defined(__aarch64__) || defined(__arm64__)
    const char* arch = "arm";
#else
    const char* arch = "x86";
#endif
    snprintf(g_wick_ua_params, sizeof(g_wick_ua_params),
        "{\"userAgent\":\"Mozilla/5.0 (%s) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/%d.0.0.0 Safari/537.36\","
        "\"acceptLanguage\":\"en-US,en\",\"platform\":\"%s\","
        "\"userAgentMetadata\":{\"brands\":%s,\"fullVersionList\":%s,\"fullVersion\":\"%s\","
        "\"platform\":\"%s\",\"platformVersion\":\"%s\",\"architecture\":\"%s\",\"bitness\":\"64\","
        "\"model\":\"\",\"mobile\":false,\"wow64\":false,\"formFactors\":[\"Desktop\"]}}",
        ua_os, major, nav_platform, brands, full_list, full, platform, pv, arch);
}

// memmem, which glibc declares only under _GNU_SOURCE.
static const char* wick_find(const char* hay, size_t hay_len, const char* needle) {
    size_t n = strlen(needle);
    if (n == 0 || hay_len < n) return NULL;
    for (size_t i = 0; i + n <= hay_len; i++) {
        if (hay[i] == needle[0] && memcmp(hay + i, needle, n) == 0) return hay + i;
    }
    return NULL;
}

// One DevTools command, to the page (session NULL) or an attached target.
static int wick_devtools_send(cef_browser_t* browser, const char* session,
                              const char* method, const char* params) {
    static int msg_id = 900000;
    cef_browser_host_t* host = browser->get_host(browser);
    if (!host) return -1;
    int id = msg_id;
    char msg[2400];
    int n;
    if (session) {
        n = snprintf(msg, sizeof(msg), "{\"id\":%d,\"sessionId\":\"%s\",\"method\":\"%s\",\"params\":%s}",
                     msg_id++, session, method, params);
    } else {
        n = snprintf(msg, sizeof(msg), "{\"id\":%d,\"method\":\"%s\",\"params\":%s}",
                     msg_id++, method, params);
    }
    if (n > 0 && (size_t)n < sizeof(msg) && !host->send_dev_tools_message(host, msg, (size_t)n)) {
        fprintf(stderr, "wick-renderer: DevTools %s not sent\n", method);
    }
    host->base.release(&host->base);
    return id;
}

// Not waitForDebuggerOnStart: CEF doesn't resume a target paused that way
// (Runtime.runIfWaitingForDebugger succeeds, but its scripts never run). The
// attach event comes as the target is created, before its document
// commits, so the override still precedes the target's scripts.
static const char* WICK_AUTO_ATTACH =
    "{\"autoAttach\":true,\"waitForDebuggerOnStart\":false,\"flatten\":true}";

// The id of the page's first override, and whether DevTools has answered
// it (see wick_apply_ua_override).
static int g_wick_ua_first_id = -1;
static int g_wick_ua_acked = 0;

// A target the page opened (a cross-site iframe, a worker): give it the
// override, and attach to its own children the same way.
static int CEF_CALLBACK wick_on_devtools_message(cef_dev_tools_message_observer_t* self,
                                                 cef_browser_t* browser,
                                                 const void* message, size_t size) {
    (void)self;
    const char* m = (const char*)message;
    if (!g_wick_ua_acked && g_wick_ua_first_id >= 0) {
        char id[24];
        snprintf(id, sizeof(id), "\"id\":%d,", g_wick_ua_first_id);
        if (wick_find(m, size, id)) g_wick_ua_acked = 1;
    }
    if (!wick_find(m, size, "\"method\":\"Target.attachedToTarget\"")) return 0;
    const char* params = wick_find(m, size, "\"params\":{");
    if (!params) return 0;
    const char* end = m + size;
    const char* sid = wick_find(params, (size_t)(end - params), "\"sessionId\":\"");
    if (!sid) return 0;
    sid += 13;
    const char* sid_end = memchr(sid, '"', (size_t)(end - sid));
    if (!sid_end || sid_end - sid >= 128) return 0;
    char session[128];
    memcpy(session, sid, (size_t)(sid_end - sid));
    session[sid_end - sid] = 0;
    const char* type = wick_find(params, (size_t)(end - params), "\"type\":\"");
    int frame = type && (strncmp(type + 8, "iframe\"", 7) == 0 || strncmp(type + 8, "page\"", 5) == 0);
    wick_build_ua_params();
    // Frames take the Emulation override (it reaches navigator in the
    // page); workers have no Emulation domain, and Network's covers them.
    wick_devtools_send(browser, session,
                       frame ? "Emulation.setUserAgentOverride" : "Network.setUserAgentOverride",
                       g_wick_ua_params);
    // Auto-attach covers a target's direct children only: every attached
    // target (an iframe's iframes, a worker's own workers) needs it too.
    wick_devtools_send(browser, session, "Target.setAutoAttach", WICK_AUTO_ATTACH);
    return 0;
}

static void CEF_CALLBACK wick_obs_add_ref(cef_base_ref_counted_t* b) { (void)b; }
static int CEF_CALLBACK wick_obs_release(cef_base_ref_counted_t* b) { (void)b; return 1; }
static int CEF_CALLBACK wick_obs_has_one(cef_base_ref_counted_t* b) { (void)b; return 1; }
static int CEF_CALLBACK wick_obs_has_any(cef_base_ref_counted_t* b) { (void)b; return 1; }
static cef_dev_tools_message_observer_t g_wick_devtools_observer;
static cef_registration_t* g_wick_devtools_registration;

// Once per browser, when it's created: the observer above, then the
// override and auto-attach on the page itself.
static void wick_setup_ua_override(cef_browser_t* browser) {
    if (!browser) return;
    cef_browser_host_t* host = browser->get_host(browser);
    if (!host) return;
    if (!g_wick_devtools_registration) {
        memset(&g_wick_devtools_observer, 0, sizeof(g_wick_devtools_observer));
        g_wick_devtools_observer.base.size = sizeof(g_wick_devtools_observer);
        g_wick_devtools_observer.base.add_ref = wick_obs_add_ref;
        g_wick_devtools_observer.base.release = wick_obs_release;
        g_wick_devtools_observer.base.has_one_ref = wick_obs_has_one;
        g_wick_devtools_observer.base.has_at_least_one_ref = wick_obs_has_any;
        g_wick_devtools_observer.on_dev_tools_message = wick_on_devtools_message;
        g_wick_devtools_registration =
            host->add_dev_tools_message_observer(host, &g_wick_devtools_observer);
    }
    host->base.release(&host->base);
    wick_build_ua_params();
    g_wick_ua_first_id =
        wick_devtools_send(browser, NULL, "Emulation.setUserAgentOverride", g_wick_ua_params);
    wick_devtools_send(browser, NULL, "Target.setAutoAttach", WICK_AUTO_ATTACH);
}

// Before each load. DevTools messages are asynchronous, and a browser's
// first navigation could otherwise commit before its override applies (its
// scripts then see CEF's default brands): the first load waits, at most 3
// seconds, for DevTools to answer the override.
static void wick_apply_ua_override(cef_browser_t* browser) {
    if (!browser) return;
    for (int i = 0; i < 300 && !g_wick_ua_acked && g_wick_ua_first_id >= 0; i++) {
        cef_do_message_loop_work();
        usleep(10000);
    }
    wick_build_ua_params();
    wick_devtools_send(browser, NULL, "Emulation.setUserAgentOverride", g_wick_ua_params);
}
