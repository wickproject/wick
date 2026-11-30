pub mod ffi;

use anyhow::{bail, Result};
use std::ffi::CString;
use std::os::raw::c_void;
use std::path::Path;
use std::sync::Mutex;
use tokio::sync::oneshot;

const READ_BUFFER_SIZE: u64 = 32 * 1024; // 32KB per read

/// A Cronet-backed HTTP engine with Chrome-identical TLS/HTTP2/QUIC.
pub struct Engine {
    engine: ffi::Cronet_EnginePtr,
    executor: ffi::Cronet_ExecutorPtr,
}

unsafe impl Send for Engine {}
unsafe impl Sync for Engine {}

impl Engine {
    pub fn new(storage_path: &Path, user_agent: &str, proxy: Option<&str>) -> Result<Self> {
        std::fs::create_dir_all(storage_path)?;

        let ua = CString::new(user_agent)?;
        let sp = CString::new(storage_path.to_string_lossy().as_ref())?;

        unsafe {
            let params = ffi::Cronet_EngineParams_Create();
            ffi::Cronet_EngineParams_enable_http2_set(params, true);
            ffi::Cronet_EngineParams_enable_quic_set(params, true);
            ffi::Cronet_EngineParams_enable_brotli_set(params, true);
            ffi::Cronet_EngineParams_user_agent_set(params, ua.as_ptr());
            ffi::Cronet_EngineParams_storage_path_set(params, sp.as_ptr());
            // No HTTP response cache: an agent re-reading a page (say, a
            // file it just pushed) must get the current copy. Chrome's
            // address-bar navigation doesn't send Cache-Control, so this
            // is what keeps responses fresh.
            ffi::Cronet_EngineParams_http_cache_mode_set(params, ffi::HTTP_CACHE_MODE_DISABLED);
            ffi::Cronet_EngineParams_enable_check_result_set(params, false);

            // Configure SOCKS proxy if specified
            if let Some(proxy_url) = proxy {
                let opts = format!(r#"{{"proxy_rules":"{}"}}"#, proxy_url);
                let c_opts = CString::new(opts)?;
                ffi::Cronet_EngineParams_experimental_options_set(params, c_opts.as_ptr());
            }

            let engine = ffi::Cronet_Engine_Create();
            let result = ffi::Cronet_Engine_StartWithParams(engine, params);
            ffi::Cronet_EngineParams_Destroy(params);

            if result != ffi::RESULT_SUCCESS {
                ffi::Cronet_Engine_Destroy(engine);
                bail!("Cronet engine start failed: result={}", result);
            }

            let executor = ffi::Cronet_Executor_CreateWith(executor_execute);

            Ok(Self { engine, executor })
        }
    }

    /// Make an HTTP GET request. A redirect that leaves the request's scheme and host
    /// (`pin_host`) isn't followed, nor, with `stop_every_redirect`, any
    /// redirect: the response comes back with `stopped_redirect` set, so
    /// the caller can choose headers (a Cookie) for the new URL.
    pub async fn get_pinned(
        &self,
        url: &str,
        headers: &[(&str, &str)],
        pin_host: Option<&str>,
        stop_every_redirect: bool,
    ) -> Result<Response> {
        let (tx, rx) = oneshot::channel();

        // All raw pointer work happens synchronously before the await.
        // Cronet callbacks own cleanup of request/callback/state after Start.
        self.start_request(url, headers, pin_host, stop_every_redirect, tx)?;

        // Only the receiver crosses the await boundary — it's Send.
        rx.await.map_err(|_| anyhow::anyhow!("request cancelled"))?
    }

    fn start_request(
        &self,
        url: &str,
        headers: &[(&str, &str)],
        pin_host: Option<&str>,
        stop_every_redirect: bool,
        tx: oneshot::Sender<Result<Response>>,
    ) -> Result<()> {
        let state = Box::new(RequestState {
            body: Mutex::new(Vec::new()),
            status_code: std::sync::atomic::AtomicI32::new(0),
            sender: Mutex::new(Some(tx)),
            error: Mutex::new(None),
            request: Mutex::new(std::ptr::null_mut()),
            callback: Mutex::new(std::ptr::null_mut()),
            final_url: Mutex::new(None),
            content_type: Mutex::new(None),
            pin_host: pin_host.map(|h| {
                let scheme = url::Url::parse(url).map(|u| u.scheme().to_string()).unwrap_or_default();
                (scheme, h.to_ascii_lowercase())
            }),
            stopped_redirect: Mutex::new(None),
            stop_every_redirect,
        });
        let state_ptr = Box::into_raw(state) as *mut c_void;

        let c_url = CString::new(url)?;

        unsafe {
            let callback = ffi::Cronet_UrlRequestCallback_CreateWith(
                on_redirect_received,
                on_response_started,
                on_read_completed,
                on_succeeded,
                on_failed,
                on_canceled,
            );
            ffi::Cronet_UrlRequestCallback_SetClientContext(callback, state_ptr);

            let params = ffi::Cronet_UrlRequestParams_Create();
            let method = CString::new("GET").unwrap();
            ffi::Cronet_UrlRequestParams_http_method_set(params, method.as_ptr());
            // HIGHEST, as Chrome uses for a top-level page: it sends
            // `priority: u=0, i` (MEDIUM, the default, sends u=1).
            ffi::Cronet_UrlRequestParams_priority_set(params, 4);

            for (name, value) in headers {
                let h = ffi::Cronet_HttpHeader_Create();
                let cn = CString::new(*name)?;
                let cv = CString::new(*value)?;
                ffi::Cronet_HttpHeader_name_set(h, cn.as_ptr());
                ffi::Cronet_HttpHeader_value_set(h, cv.as_ptr());
                ffi::Cronet_UrlRequestParams_request_headers_add(params, h);
                ffi::Cronet_HttpHeader_Destroy(h);
            }

            let request = ffi::Cronet_UrlRequest_Create();
            let result = ffi::Cronet_UrlRequest_InitWithParams(
                request, self.engine, c_url.as_ptr(), params, callback, self.executor,
            );
            ffi::Cronet_UrlRequestParams_Destroy(params);

            if result != ffi::RESULT_SUCCESS {
                let _ = Box::from_raw(state_ptr as *mut RequestState);
                ffi::Cronet_UrlRequest_Destroy(request);
                ffi::Cronet_UrlRequestCallback_Destroy(callback);
                bail!("Cronet request init failed: result={}", result);
            }

            // Store pointers for cleanup in callbacks
            let state_ref = &*(state_ptr as *const RequestState);
            *state_ref.request.lock().unwrap() = request;
            *state_ref.callback.lock().unwrap() = callback;

            let start_result = ffi::Cronet_UrlRequest_Start(request);
            if start_result != ffi::RESULT_SUCCESS {
                let _ = Box::from_raw(state_ptr as *mut RequestState);
                ffi::Cronet_UrlRequest_Destroy(request);
                ffi::Cronet_UrlRequestCallback_Destroy(callback);
                bail!("Cronet request start failed: result={}", start_result);
            }

            Ok(())
        }
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        unsafe {
            ffi::Cronet_Engine_Shutdown(self.engine);
            ffi::Cronet_Engine_Destroy(self.engine);
            ffi::Cronet_Executor_Destroy(self.executor);
        }
    }
}

pub struct Response {
    pub status_code: u16,
    pub body: Vec<u8>,
    /// Where the last redirect pointed, if the request was redirected.
    pub final_url: Option<String>,
    /// The final response's Content-Type header, if it sent one.
    pub content_type: Option<String>,
    /// For `get_pinned`: where a redirect off the request's origin (scheme
    /// or host) pointed, which wasn't followed. The response is otherwise
    /// empty.
    pub stopped_redirect: Option<String>,
}

impl Response {
    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }
}

// ── Internal state ──────────────────────────────────────────────

struct RequestState {
    body: Mutex<Vec<u8>>,
    status_code: std::sync::atomic::AtomicI32,
    sender: Mutex<Option<oneshot::Sender<Result<Response>>>>,
    error: Mutex<Option<String>>,
    request: Mutex<ffi::Cronet_UrlRequestPtr>,
    callback: Mutex<ffi::Cronet_UrlRequestCallbackPtr>,
    final_url: Mutex<Option<String>>,
    content_type: Mutex<Option<String>>,
    /// (scheme, host) a pinned request must stay on.
    pin_host: Option<(String, String)>,
    stopped_redirect: Mutex<Option<String>>,
    /// Stop at any redirect, not only one that leaves the origin: the
    /// request's cookies depend on the path.
    stop_every_redirect: bool,
}

fn get_state(callback: ffi::Cronet_UrlRequestCallbackPtr) -> &'static RequestState {
    unsafe {
        let ctx = ffi::Cronet_UrlRequestCallback_GetClientContext(callback);
        &*(ctx as *const RequestState)
    }
}

fn complete(state: &RequestState, result: Result<Response>) {
    if let Some(tx) = state.sender.lock().unwrap().take() {
        let _ = tx.send(result);
    }
}

// ── Executor callback ───────────────────────────────────────────

unsafe extern "C" fn executor_execute(
    _executor: ffi::Cronet_ExecutorPtr,
    command: ffi::Cronet_RunnablePtr,
) {
    // Run the command on the current thread (Cronet's network thread).
    ffi::Cronet_Runnable_Run(command);
    ffi::Cronet_Runnable_Destroy(command);
}

// ── Request callbacks ───────────────────────────────────────────

unsafe extern "C" fn on_redirect_received(
    callback: ffi::Cronet_UrlRequestCallbackPtr,
    request: ffi::Cronet_UrlRequestPtr,
    _info: ffi::Cronet_UrlResponseInfoPtr,
    new_location: ffi::Cronet_String,
) {
    // Remember where we were sent (Cronet passes an absolute URL), so
    // callers can resolve relative links against the final page.
    let state = get_state(callback);
    if !new_location.is_null() {
        let loc = std::ffi::CStr::from_ptr(new_location).to_string_lossy().into_owned();
        if let Some((scheme, host)) = &state.pin_host {
            let same_origin = url::Url::parse(&loc)
                .ok()
                .is_some_and(|u| {
                    u.scheme() == scheme && u.host_str().is_some_and(|h| h.eq_ignore_ascii_case(host))
                });
            if !same_origin || state.stop_every_redirect {
                *state.stopped_redirect.lock().unwrap() = Some(loc);
                ffi::Cronet_UrlRequest_Cancel(request);
                return;
            }
        }
        *state.final_url.lock().unwrap() = Some(loc);
    }
    // Follow all other redirects automatically
    ffi::Cronet_UrlRequest_FollowRedirect(request);
}

unsafe extern "C" fn on_response_started(
    callback: ffi::Cronet_UrlRequestCallbackPtr,
    request: ffi::Cronet_UrlRequestPtr,
    info: ffi::Cronet_UrlResponseInfoPtr,
) {
    let state = get_state(callback);
    let code = ffi::Cronet_UrlResponseInfo_http_status_code_get(info);
    state.status_code.store(code, std::sync::atomic::Ordering::SeqCst);
    *state.content_type.lock().unwrap() = header_value(info, "content-type");

    // Start reading the response body
    let buffer = ffi::Cronet_Buffer_Create();
    ffi::Cronet_Buffer_InitWithAlloc(buffer, READ_BUFFER_SIZE);
    ffi::Cronet_UrlRequest_Read(request, buffer);
}

unsafe extern "C" fn on_read_completed(
    callback: ffi::Cronet_UrlRequestCallbackPtr,
    request: ffi::Cronet_UrlRequestPtr,
    _info: ffi::Cronet_UrlResponseInfoPtr,
    buffer: ffi::Cronet_BufferPtr,
    bytes_read: u64,
) {
    let state = get_state(callback);

    // Append read data to body
    let data_ptr = ffi::Cronet_Buffer_GetData(buffer) as *const u8;
    let slice = std::slice::from_raw_parts(data_ptr, bytes_read as usize);
    state.body.lock().unwrap().extend_from_slice(slice);

    // Continue reading
    ffi::Cronet_Buffer_InitWithAlloc(buffer, READ_BUFFER_SIZE);
    ffi::Cronet_UrlRequest_Read(request, buffer);
}

/// Clean up Cronet objects and free the state.
unsafe fn finish_request(callback: ffi::Cronet_UrlRequestCallbackPtr) -> Box<RequestState> {
    let ctx = ffi::Cronet_UrlRequestCallback_GetClientContext(callback);
    let boxed = Box::from_raw(ctx as *mut RequestState);
    let req = *boxed.request.lock().unwrap();
    let cb = *boxed.callback.lock().unwrap();
    // Note: Cronet buffers are reused across on_read_completed callbacks
    // and destroyed internally by Cronet when the request completes.
    if !req.is_null() {
        ffi::Cronet_UrlRequest_Destroy(req);
    }
    if !cb.is_null() {
        ffi::Cronet_UrlRequestCallback_Destroy(cb);
    }
    boxed
}

unsafe extern "C" fn on_succeeded(
    callback: ffi::Cronet_UrlRequestCallbackPtr,
    _request: ffi::Cronet_UrlRequestPtr,
    _info: ffi::Cronet_UrlResponseInfoPtr,
) {
    let state = get_state(callback);
    let code = state.status_code.load(std::sync::atomic::Ordering::SeqCst);
    let body = state.body.lock().unwrap().clone();
    let final_url = state.final_url.lock().unwrap().clone();
    let content_type = state.content_type.lock().unwrap().clone();

    let boxed = finish_request(callback);
    complete(
        &boxed,
        Ok(Response {
            status_code: code as u16,
            body,
            final_url,
            content_type,
            stopped_redirect: None,
        }),
    );
}

/// The first response header named `name` (ASCII case-insensitive). The
/// header objects belong to `info` and are only valid during the callback.
unsafe fn header_value(info: ffi::Cronet_UrlResponseInfoPtr, name: &str) -> Option<String> {
    if info.is_null() {
        return None;
    }
    let n = ffi::Cronet_UrlResponseInfo_all_headers_list_size(info);
    for i in 0..n {
        let h = ffi::Cronet_UrlResponseInfo_all_headers_list_at(info, i);
        if h.is_null() {
            continue;
        }
        let k = ffi::Cronet_HttpHeader_name_get(h);
        if k.is_null() || !std::ffi::CStr::from_ptr(k).to_bytes().eq_ignore_ascii_case(name.as_bytes()) {
            continue;
        }
        let v = ffi::Cronet_HttpHeader_value_get(h);
        if v.is_null() {
            return None;
        }
        return Some(std::ffi::CStr::from_ptr(v).to_string_lossy().into_owned());
    }
    None
}

unsafe extern "C" fn on_failed(
    callback: ffi::Cronet_UrlRequestCallbackPtr,
    _request: ffi::Cronet_UrlRequestPtr,
    _info: ffi::Cronet_UrlResponseInfoPtr,
    error: ffi::Cronet_ErrorPtr,
) {
    // Capture the net-error cause BEFORE finish_request tears the request
    // down — the error object is owned by Cronet and valid only for the
    // duration of this callback. The cause is embedded (in brackets) so
    // fetch::classify_transport_error can tell a user disconnect apart from
    // a site actively blocking us instead of lumping both into one opaque
    // "transport error".
    let code_name = if error.is_null() {
        "ERROR_OTHER"
    } else {
        net_error_name(ffi::Cronet_Error_error_code_get(error))
    };
    let boxed = finish_request(callback);
    complete(
        &boxed,
        Err(anyhow::anyhow!("cronet request failed [{}]", code_name)),
    );
}

/// Map a `Cronet_Error_ERROR_CODE` (include/cronet.idl_c.h) to a stable name
/// embedded in the error message. `fetch::classify_transport_error` (via
/// `candidate_cause`) matches on these (lowercased) to classify the cause.
fn net_error_name(code: std::os::raw::c_int) -> &'static str {
    match code {
        0 => "ERROR_CALLBACK",
        1 => "ERROR_HOSTNAME_NOT_RESOLVED",
        2 => "ERROR_INTERNET_DISCONNECTED",
        3 => "ERROR_NETWORK_CHANGED",
        4 => "ERROR_TIMED_OUT",
        5 => "ERROR_CONNECTION_CLOSED",
        6 => "ERROR_CONNECTION_TIMED_OUT",
        7 => "ERROR_CONNECTION_REFUSED",
        8 => "ERROR_CONNECTION_RESET",
        9 => "ERROR_ADDRESS_UNREACHABLE",
        10 => "ERROR_QUIC_PROTOCOL_FAILED",
        _ => "ERROR_OTHER",
    }
}

unsafe extern "C" fn on_canceled(
    callback: ffi::Cronet_UrlRequestCallbackPtr,
    _request: ffi::Cronet_UrlRequestPtr,
    _info: ffi::Cronet_UrlResponseInfoPtr,
) {
    let boxed = finish_request(callback);
    let stopped = boxed.stopped_redirect.lock().unwrap().take();
    match stopped {
        Some(loc) => complete(
            &boxed,
            Ok(Response {
                status_code: 0,
                body: Vec::new(),
                final_url: Some(loc.clone()),
                content_type: None,
                stopped_redirect: Some(loc),
            }),
        ),
        None => complete(&boxed, Err(anyhow::anyhow!("Cronet request cancelled"))),
    }
}
