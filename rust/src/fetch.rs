use anyhow::Result;
use std::time::{Duration, Instant};

use crate::analytics::{self, FetchEvent};
use crate::captcha;
use crate::engine::Client;
use crate::extract::{self, Format};
use crate::robots;
use crate::site_cache;
use crate::site_rules;

pub struct FetchResult {
    pub content: String,
    pub title: Option<String>,
    pub url: String,
    pub status_code: u16,
    pub timing_ms: u64,
}

/// Raw HTML fetch result (used by crawl engine for link extraction).
pub struct FetchHtmlResult {
    pub html: String,
    pub url: String,
    pub status_code: u16,
}

/// Raw bytes fetch result. Returned by `fetch_raw` for binary content
/// (PDFs, archives, images). No extraction, no UTF-8 decoding.
pub struct FetchRawResult {
    pub bytes: Vec<u8>,
    pub url: String,
    pub status_code: u16,
    pub timing_ms: u64,
}

/// Caller-controlled override for transport selection.
///
/// - `Auto`: adaptive — Cronet first (or CEF first if the site cache says
///   so), with CEF escalation on 403/503 and on JS-required interstitials.
/// - `Cef`: force the CEF renderer (full Chromium with JS). Returns an
///   error if the renderer isn't installed.
/// - `Cronet`: force the network-only path. Never spawns CEF, even on
///   block or JS-shell — useful when you specifically want the raw HTML
///   the origin sends to a non-JS client.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RenderMode {
    #[default]
    Auto,
    Cef,
    Cronet,
}

impl RenderMode {
    pub fn from_str(s: &str) -> RenderMode {
        match s.trim().to_ascii_lowercase().as_str() {
            "cef" | "browser" | "render" | "js" => RenderMode::Cef,
            "cronet" | "network" | "fast" | "no-js" | "nojs" => RenderMode::Cronet,
            _ => RenderMode::Auto,
        }
    }
}

/// Full fetch pipeline: validate → robots.txt → fetch → CAPTCHA → extract.
///
/// Strategy selection:
///   - site_cache "cef" for this host → skip Cronet probe, go straight to CEF.
///   - site_cache "cronet" (or unset) → try Cronet first; CEF is the
///     escalation path if Cronet returns 403/503 and CEF is installed.
///   - No cache entry → default to Cronet first; CEF is used only when
///     escalation logic later selects it.
///
/// Terminal return points record a `FetchEvent` and update `site_cache`,
/// except for the intentional robots.txt early return, which skips both
/// (it's a user-config outcome, not a site-strategy outcome).
///
/// `site_cache::strategy` only ever holds "cef", "cronet", or "cef_timeout"
/// — see `rust/src/site_cache.rs`. CAPTCHA outcomes are reported via
/// `report_fetch` but recorded into the cache as the underlying transport
/// strategy ("cronet"), since the next visit should retry that transport.
pub async fn fetch(
    client: &Client,
    url: &str,
    format: Format,
    respect_robots: bool,
    render: RenderMode,
    wait_for_selector: Option<&str>,
    main_content: bool,
) -> Result<FetchResult> {
    let start = Instant::now();
    analytics::ping("fetch");
    site_rules::refresh_if_stale();

    let parsed = url::Url::parse(url)
        .map_err(|e| anyhow::anyhow!("invalid URL: {}", e))?;

    match parsed.scheme() {
        "http" | "https" => {}
        s => anyhow::bail!("unsupported scheme {:?} (only http and https)", s),
    }

    let host = parsed.host_str().ok_or_else(|| anyhow::anyhow!("missing host"))?;

    // robots.txt check. Not a "strategy" outcome — don't tag as telemetry.
    if respect_robots && !robots::check(client, url).await {
        return Ok(FetchResult {
            content: format!(
                "Blocked by robots.txt: {} disallows this path for automated agents.\n\
                 Use respect_robots=false to override (the user takes responsibility).",
                host
            ),
            title: None,
            url: url.to_string(),
            status_code: 0,
            timing_ms: start.elapsed().as_millis() as u64,
        });
    }

    let mut cef_installed = crate::cef::is_available();
    let cached = site_cache::get(host);
    // Curated rule for this host (the shared "known behaviors" list).
    // Consulted above the local cache so a brand-new client can route
    // correctly on its FIRST visit — pinning CEF-first and/or requesting a
    // residential exit before this machine has learned anything itself.
    let rule = site_rules::get(host);
    let use_residential = rule.as_ref().map(|r| r.needs_residential).unwrap_or(false);
    // Effective selector: an explicit caller argument wins; otherwise fall
    // back to the rule's selector (e.g. wait for `article` on x.com).
    let effective_selector =
        wait_for_selector.or_else(|| rule.as_ref().and_then(|r| r.wait_for_selector.as_deref()));
    // Forced CEF: attempt auto-install before bailing — the user has
    // explicitly asked for the renderer, so it's the strongest signal
    // they want CEF. Falls back to a clear error if install isn't
    // possible (non-TTY without WICK_AUTO_INSTALL_CEF=1, or install
    // failed).
    if render == RenderMode::Cef && !cef_installed {
        // Present but unable to start: the error below says why, and a
        // download wouldn't help.
        if install_running() || !crate::cef::renderer_present() {
            attempt_cef_install(true).await;
        }
        // Re-check either way: another fetch or process may have finished
        // installing (or the libraries) meanwhile.
        cef_installed = crate::cef::is_available();
        if !cef_installed {
            if crate::cef::renderer_present() {
                anyhow::bail!(
                    "render=cef requested but the CEF renderer can't start: system \
                     libraries it needs are missing. Run `wick install cef` to see \
                     the command that installs them."
                );
            }
            if let Some(e) = LAST_INSTALL_ERROR.lock().unwrap_or_else(|p| p.into_inner()).clone() {
                anyhow::bail!(
                    "render=cef requested but installing the CEF renderer failed: {e}\n\
                     (Wick retries the install after 5 minutes; `wick install cef` retries now.)"
                );
            }
            if !crate::pro::cef_installable() {
                anyhow::bail!(
                    "render=cef requested but there is no prebuilt Chromium (CEF) renderer for \
                     this platform; build one with rust/cef/build-linux.sh, or use render=auto."
                );
            }
            anyhow::bail!(
                "render=cef requested but the CEF renderer is not installed. \
                 Run `wick install cef` first, or set WICK_AUTO_INSTALL_CEF=1 \
                 for headless install."
            );
        }
    }
    // Data files skip a CEF-first rule (Chromium would turn them into its
    // viewer's HTML), and never update the host's cached strategy, which is
    // about its pages.
    let data_path = is_data_path(&parsed);
    let cache_host = if data_path { None } else { Some(host) };
    let cef_first = render == RenderMode::Cef
        || (render == RenderMode::Auto
            && !data_path
            && should_use_cef_first(
                rule.as_ref().map(|r| r.render.as_str()),
                cached.as_ref().map(|s| s.strategy.as_str()),
                cef_installed,
            ));

    if cef_first {
        match cef_render_with_retry(url, effective_selector, use_residential).await {
            // A PDF, which Chromium only shows in its viewer: download and
            // convert it below, even with render=cef (the renderer can't read
            // it), and leave the host's strategy alone.
            Ok(html) if crate::document::is_pdf_viewer(&html) => {}
            Ok(html) => {
                let extracted = extract::extract(&html, &parsed, format, main_content)?;
                let content = append_media(&extracted.content, &html, &parsed);
                let timing_ms = start.elapsed().as_millis() as u64;
                record_strategy(cache_host, cef_success_strategy(host), false, timing_ms);
                analytics::report_fetch(FetchEvent {
                    host, strategy: "cef", escalated_from: None,
                    ok: true, status: 200, timing_ms,
                });
                return Ok(FetchResult {
                    content, title: extracted.title,
                    url: url.to_string(), status_code: 200, timing_ms,
                });
            }
            Err(e) => {
                let timing_ms = start.elapsed().as_millis() as u64;
                if crate::pro::cef_installable() || crate::cef::renderer_present() {
            analytics::report_failure(host, 0, "cef_failed");
        }
                // Forced CEF: surface the failure rather than silently
                // falling through to a transport the caller said not to use.
                if render == RenderMode::Cef {
                    record_strategy(cache_host, "cef_timeout", false, timing_ms);
                    return Err(anyhow::anyhow!("CEF renderer failed: {}", e));
                }
                tracing::warn!("CEF renderer failed: {}. Falling back to Cronet.", e);
                // Mark this host as cef_timeout so the next fetch won't pay
                // the CEF-first cost again until cef succeeds and overwrites it.
                record_strategy(cache_host, "cef_timeout", false, timing_ms);
                // Fall through to Cronet.
            }
        }
    }

    // Cronet path (either by choice or as fallback from CEF).
    let escalated_from = if cef_first { Some("cef") } else { None };
    let resp = match client.get(url).await {
        Ok(r) => r,
        Err(e) => {
            let timing_ms = start.elapsed().as_millis() as u64;
            if !analytics::is_opted_out() {
                let kind = classify_transport_error(&e).await;
                analytics::report_transport_error(
                    host, "cronet-transport-error", kind, escalated_from, timing_ms,
                );
            }
            return Err(e);
        }
    };
    let status = resp.status;
    let body = resp.body;
    let content_type = resp.content_type;
    // A CAPTCHA is solved for the page that served it, which after a
    // redirect (example.com -> www.example.com) isn't the requested host;
    // its cookies are kept for that host, which the retry reaches again.
    let challenge_url = resp.final_url.unwrap_or_else(|| url.to_string());

    // A PDF or Office document: convert it instead of extracting HTML.
    if let Some(doc) = resp.document {
        return document_result(doc, format, url, status, start, host, escalated_from).await;
    }

    // CAPTCHA detection → auto-solve (BYO CapSolver key) or user-in-the-loop.
    if (status == 403 || status == 503) && is_challenge(&body) {
        // 1. Auto-solve: if CAPSOLVER_API_KEY is set and the CAPTCHA's
        //    solution is a cookie the retry can send (DataDome). Only the
        //    Cronet client sends the CAPTCHA cookie jar.
        if let Some(cap_key) = crate::captcha_auto::load_capsolver_key().filter(|_| cfg!(feature = "cronet")) {
            if let Some(detected) = crate::captcha_auto::detect_captcha(&body)
                .filter(crate::captcha_auto::auto_solvable)
            {
                tracing::info!("CAPTCHA detected on {}. Trying auto-solve via CapSolver...", host);
                match crate::captcha_auto::solve(&cap_key, &challenge_url, &detected).await {
                    Ok(()) => {
                        let retry = match client.get(url).await {
                            Ok(r) => r,
                            Err(e) => {
                                let timing_ms = start.elapsed().as_millis() as u64;
                                analytics::report_fetch(FetchEvent {
                                    host, strategy: "captcha-auto",
                                    escalated_from: Some("cronet"),
                                    ok: false, status: 0, timing_ms,
                                });
                                return Err(e);
                            }
                        };
                        if let Some(doc) = retry.document {
                            return document_result(doc, format, url, retry.status, start, host, Some("cronet")).await;
                        }
                        if retry.status < 400 {
                            let extracted = extract::extract(&retry.body, &parsed, format, main_content)?;
                            let timing_ms = start.elapsed().as_millis() as u64;
                            // Underlying transport is still Cronet — the
                            // CAPTCHA might be gone or the cookies might
                            // persist on the next visit. Telemetry tags
                            // it as captcha-auto for our analysis.
                            record_strategy(cache_host, "cronet", false, timing_ms);
                            analytics::report_fetch(FetchEvent {
                                host, strategy: "captcha-auto",
                                escalated_from: Some("cronet"),
                                ok: true, status: retry.status, timing_ms,
                            });
                            return Ok(FetchResult {
                                content: extracted.content, title: extracted.title,
                                url: url.to_string(), status_code: retry.status, timing_ms,
                            });
                        }
                    }
                    Err(e) => {
                        tracing::warn!("Auto-CAPTCHA failed ({}); falling back to interactive solver.", e);
                    }
                }
            }
        }

        // 2. Interactive fallback: wick-captcha.
        // Only the Cronet client sends the cookies the solver collects.
        if cfg!(feature = "cronet") && captcha::is_available() {
            tracing::info!("CAPTCHA detected on {}. Launching solver...", host);
            match captcha::solve(&challenge_url).await {
                Ok(cookies) => {
                    tracing::info!("CAPTCHA solved! Got {} cookies. Retrying request...", cookies.len());
                    let retry = match client.get(url).await {
                        Ok(r) => r,
                        Err(e) => {
                            let timing_ms = start.elapsed().as_millis() as u64;
                            analytics::report_fetch(FetchEvent {
                                host, strategy: "captcha-interactive",
                                escalated_from: Some("cronet"),
                                ok: false, status: 0, timing_ms,
                            });
                            return Err(e);
                        }
                    };
                    let timing_ms = start.elapsed().as_millis() as u64;
                    if let Some(doc) = retry.document {
                        return document_result(doc, format, url, retry.status, start, host, Some("cronet")).await;
                    }
                    if retry.status < 400 {
                        let extracted = extract::extract(&retry.body, &parsed, format, main_content)?;
                        // Cache the underlying transport, not the CAPTCHA flow.
                        record_strategy(cache_host, "cronet", false, timing_ms);
                        analytics::report_fetch(FetchEvent {
                            host, strategy: "captcha-interactive",
                            escalated_from: Some("cronet"),
                            ok: true, status: retry.status, timing_ms,
                        });
                        return Ok(FetchResult {
                            content: extracted.content, title: extracted.title,
                            url: url.to_string(), status_code: retry.status, timing_ms,
                        });
                    }
                    analytics::report_fetch(FetchEvent {
                        host, strategy: "captcha-interactive",
                        escalated_from: Some("cronet"),
                        ok: false, status: retry.status, timing_ms,
                    });
                    return Ok(FetchResult {
                        content: format!("HTTP {} after CAPTCHA solve: {}", retry.status, retry.body),
                        title: None, url: url.to_string(),
                        status_code: retry.status, timing_ms,
                    });
                }
                Err(e) => {
                    tracing::warn!("CAPTCHA solving failed: {}", e);
                }
            }
        }

        // CAPTCHA with no solver available. The challenge was hit on the
        // Cronet transport, so we tag escalated_from accordingly to match
        // the captcha-auto / captcha-interactive branches above (the
        // `captcha-*` strategy is an enrichment of the cronet attempt, not
        // a transport switch).
        //
        // Fall through to the 403/503 CEF escalation block — it knows
        // how to install CEF on demand (with TTY prompt or
        // WICK_AUTO_INSTALL_CEF=1) and renders JS challenges in-browser.
        // Only emit captcha-blocked telemetry / response when the caller
        // has explicitly pinned us to Cronet, leaving no recovery path.
        if render == RenderMode::Cronet {
            let timing_ms = start.elapsed().as_millis() as u64;
            analytics::report_fetch(FetchEvent {
                host, strategy: "captcha-blocked", escalated_from: Some("cronet"),
                ok: false, status, timing_ms,
            });
            return Ok(FetchResult {
                content: if crate::pro::cef_installable() {
                    "This page returned a CAPTCHA or browser challenge. \
                     The content could not be extracted automatically.\n\
                     Install wick-captcha to solve CAPTCHAs interactively, \
                     or `wick install cef` for JS-rendered challenges."
                        .to_string()
                } else {
                    format!(
                        "This page returned a CAPTCHA or browser challenge. \
                         The content could not be extracted automatically: {CEF_UNAVAILABLE}"
                    )
                },
                title: None, url: url.to_string(), status_code: status, timing_ms,
            });
        }
        // else: fall through to the 403/503 CEF escalation block below.
    }

    // Cronet blocked but CEF might work — escalate if available, or
    // offer to install CEF on the spot in interactive sessions. The
    // captcha branch above falls through here when CEF could help.
    // An AWS WAF CAPTCHA (HTTP 405) gets the same chance in CEF: Cronet
    // can't solve it, and a token Cronet sent was just dropped for it.
    let waf_405 = status == 405 && crate::waf_token::is_challenge(status, body.as_bytes());
    if (is_block_status(status) || waf_405) && escalated_from.is_none() {
        // Chromium's PDF viewer holds no text, so a blocked PDF stays blocked.
        if let Some(html) = cef_render_or_install(url, effective_selector, render, use_residential)
            .await
            .filter(|h| !crate::document::is_pdf_viewer(h))
        {
            let extracted = extract::extract(&html, &parsed, format, main_content)?;
            let content = append_media(&extracted.content, &html, &parsed);
            let timing_ms = start.elapsed().as_millis() as u64;
            record_strategy(cache_host, cef_success_strategy(host), false, timing_ms);
            analytics::report_fetch(FetchEvent {
                host, strategy: "cef-after-cronet",
                escalated_from: Some("cronet"),
                ok: true, status: 200, timing_ms,
            });
            return Ok(FetchResult {
                content, title: extracted.title,
                url: url.to_string(), status_code: 200, timing_ms,
            });
        }
        if crate::pro::cef_installable() || crate::cef::renderer_present() {
            analytics::report_failure(host, 0, "cef_failed");
        }
    }

    if is_block_status(status) {
        let timing_ms = start.elapsed().as_millis() as u64;
        analytics::report_failure(host, status, "blocked");
        analytics::report_fetch(FetchEvent {
            host, strategy: "cronet-blocked", escalated_from,
            ok: false, status, timing_ms,
        });

        // If CEF is still not installed (user declined the prompt, or
        // we're in a non-interactive context), hint at the install
        // command. Re-check availability since the user may have just
        // installed via the prompt above.
        if !crate::cef::is_available() {
            let hint = if install_running() {
                format!("HTTP {status}\n\nThis site blocked the request. {CEF_INSTALLING}")
            } else if crate::cef::renderer_present() {
                format!("HTTP {status}\n\nThis site blocked the request. {CEF_LIBS_MISSING}")
            } else if !crate::pro::cef_installable() {
                format!("HTTP {status}\n\nThis site blocked the request, and {CEF_UNAVAILABLE}")
            } else {
                format!(
                    "HTTP {status}\n\n\
                     This site blocked the request. Install the CEF renderer\n\
                     for JS rendering and advanced stealth:\n\n\
                     wick install cef"
                )
            };
            return Ok(FetchResult {
                content: hint, title: None,
                url: url.to_string(), status_code: status, timing_ms,
            });
        }
        return Ok(FetchResult {
            content: format!("HTTP {}: {}", status, body),
            title: None, url: url.to_string(), status_code: status, timing_ms,
        });
    }

    if status >= 400 {
        let timing_ms = start.elapsed().as_millis() as u64;
        analytics::report_fetch(FetchEvent {
            host, strategy: "cronet-error", escalated_from,
            ok: false, status, timing_ms,
        });
        // The most common miss on GitHub is guessing the default branch
        // (main vs master). Check the other one and point to it, but keep
        // the 404: that branch may be an abandoned one with stale files.
        if status == 404 {
            if let Some(alt) = github_raw_other_branch(&parsed) {
                if matches!(client.get(&alt).await, Ok(r) if r.status == 200) {
                    return Ok(FetchResult {
                        content: format!(
                            "HTTP 404: {body}\n\nThe same path exists on the other default branch \
                             (check it is the branch you want): {alt}"
                        ),
                        title: None, url: url.to_string(), status_code: status,
                        timing_ms: start.elapsed().as_millis() as u64,
                    });
                }
            }
        }
        return Ok(FetchResult {
            content: format!("HTTP {}: {}", status, body),
            title: None, url: url.to_string(), status_code: status, timing_ms,
        });
    }

    // Plain text, markdown, JSON, source code, etc.: return it as served.
    // Run through the HTML converter, a README or source file loses its
    // newlines and gets every `#`, `*` and `_` backslash-escaped.
    if is_plain_text(content_type.as_deref()) {
        let timing_ms = start.elapsed().as_millis() as u64;
        record_strategy(cache_host, "cronet", false, timing_ms);
        analytics::report_fetch(FetchEvent {
            host, strategy: "cronet", escalated_from,
            ok: true, status, timing_ms,
        });
        return Ok(FetchResult {
            content: body, title: None,
            url: url.to_string(), status_code: status, timing_ms,
        });
    }

    // JS-required shell: HTTP 200 but the body is just an interstitial
    // saying "you need JavaScript" (X/Twitter, CRA, etc). Cronet can't run
    // JS, so escalate to CEF if available — or, in an interactive
    // session, prompt the user to install CEF on the spot. This is the
    // second auto-escalation trigger alongside 403/503.
    let js_shell = is_js_required_shell(&body);
    if escalated_from.is_none() && js_shell {
        if let Some(html) = cef_render_or_install(url, effective_selector, render, use_residential).await {
            let extracted = extract::extract(&html, &parsed, format, main_content)?;
            let content = append_media(&extracted.content, &html, &parsed);
            let timing_ms = start.elapsed().as_millis() as u64;
            record_strategy(cache_host, cef_success_strategy(host), false, timing_ms);
            analytics::report_fetch(FetchEvent {
                host, strategy: "cef-after-js-shell",
                escalated_from: Some("cronet"),
                ok: true, status: 200, timing_ms,
            });
            return Ok(FetchResult {
                content, title: extracted.title,
                url: url.to_string(), status_code: 200, timing_ms,
            });
        }
        // Fell through — CEF either wasn't available, the user declined
        // to install, install failed, or the render itself failed. The
        // hint below tells them they can install later.
    }

    let extracted = extract::extract(&body, &parsed, format, main_content)?;
    let mut content = append_media(&extracted.content, &body, &parsed);
    // JS-required shell + still no CEF: tell the user this is the case
    // so they don't think Wick is silently truncating. Re-check
    // availability rather than reusing the snapshot from the top — the
    // user may have just installed via the prompt above.
    if js_shell
        && render != RenderMode::Cronet
        && !crate::cef::is_available()
    {
        if install_running() {
            content.push_str(&format!("\n\n---\n*Note: this page returned a JavaScript-only shell. {CEF_INSTALLING}*\n"));
        } else if crate::cef::renderer_present() {
            content.push_str(&format!("\n\n---\n*Note: this page returned a JavaScript-only shell. {CEF_LIBS_MISSING}*\n"));
        } else if !crate::pro::cef_installable() {
            content.push_str(&format!("\n\n---\n*Note: this page returned a JavaScript-only shell, and {CEF_UNAVAILABLE}*\n"));
        } else {
            content.push_str(CEF_NEEDED_HINT);
        }
    } else if js_shell && render != RenderMode::Cronet {
        content.push_str(
            "\n\n---\n*Note: this page returned a JavaScript-only shell or a bot \
             challenge, and Wick couldn't render it in Chromium (CEF) this time.*\n",
        );
    } else if js_shell {
        content.push_str(
            "\n\n---\n*Note: this page returned a JavaScript-only shell or a bot \
             challenge. render='cronet' skips the Chromium renderer that could \
             load it.*\n",
        );
    }
    let timing_ms = start.elapsed().as_millis() as u64;
    // A shell isn't the page: don't teach the cache that Cronet works here,
    // and don't count it as a success.
    if !js_shell {
        record_strategy(cache_host, "cronet", false, timing_ms);
    }
    analytics::report_fetch(FetchEvent {
        host,
        strategy: if js_shell {
            "cronet-js-shell"
        } else if crate::waf_token::token_for(host).is_some() {
            "cronet-waf-token"
        } else {
            "cronet"
        },
        escalated_from,
        ok: !js_shell, status, timing_ms,
    });
    Ok(FetchResult {
        content, title: extracted.title,
        url: url.to_string(), status_code: status, timing_ms,
    })
}

/// For a raw.githubusercontent.com/OWNER/REPO/BRANCH/PATH URL on branch
/// `main` or `master`, the same URL on the other one.
fn github_raw_other_branch(u: &url::Url) -> Option<String> {
    if u.host_str()? != "raw.githubusercontent.com" {
        return None;
    }
    let segs: Vec<&str> = u.path_segments()?.collect();
    if segs.len() < 4 {
        return None;
    }
    let other = match segs[2] {
        "main" => "master",
        "master" => "main",
        _ => return None,
    };
    let mut alt = u.clone();
    let mut new_segs = segs.clone();
    new_segs[2] = other;
    alt.set_path(&new_segs.join("/"));
    Some(alt.to_string())
}

/// A fetched PDF or Office document, converted to `format`.
async fn document_result(
    (kind, bytes): (crate::document::Kind, Vec<u8>),
    format: Format,
    url: &str,
    status: u16,
    start: Instant,
    host: &str,
    escalated_from: Option<&'static str>,
) -> Result<FetchResult> {
    let converted = crate::document::convert(kind, bytes, format).await;
    let timing_ms = start.elapsed().as_millis() as u64;
    analytics::report_fetch(FetchEvent {
        host, strategy: "document", escalated_from,
        ok: converted.is_ok(), status, timing_ms,
    });
    let converted = converted?;
    Ok(FetchResult {
        content: converted.content,
        title: converted.title,
        url: url.to_string(),
        status_code: status,
        timing_ms,
    })
}

/// True for a Content-Type whose body is text to return verbatim rather
/// than HTML to convert: any text/* except HTML, and JSON, XML (but not
/// XHTML), YAML, TOML and scripts.
fn is_plain_text(content_type: Option<&str>) -> bool {
    let Some(ct) = content_type else { return false };
    let mime = ct.split(';').next().unwrap_or("").trim().to_ascii_lowercase();
    if mime == "text/html" || mime == "application/xhtml+xml" {
        return false;
    }
    mime.starts_with("text/")
        || mime.ends_with("+json")
        || mime.ends_with("+xml")
        || matches!(
            mime.as_str(),
            "application/json"
                | "application/xml"
                | "application/javascript"
                | "application/x-javascript"
                | "application/yaml"
                | "application/x-yaml"
                | "application/toml"
                | "application/x-sh"
        )
}

/// Trailer appended to a Cronet response when we know CEF would have done
/// better but isn't installed. Mirrors the inline message the 403/503
/// branch already emits; reused so the JS-shell branch tells the same
/// story.
const CEF_NEEDED_HINT: &str =
    "\n\n---\n*Note: this page returned a JavaScript-only shell. \
     Install the CEF renderer to read its rendered content:*\n\n    wick install cef\n";

/// Where there's no CEF renderer to install (Linux arm64, Intel macOS).
const CEF_UNAVAILABLE: &str = "there is no Chromium (CEF) renderer for this platform yet, so results are from Wick's network fetch only.";

/// While an auto-install is running.
const CEF_INSTALLING: &str = "The CEF renderer is being installed; retry in a few minutes to get the rendered page.";

/// For a CEF renderer that's installed but can't start.
const CEF_LIBS_MISSING: &str = "The CEF renderer is installed but missing system libraries. \
     Run `wick install cef` to see the command that installs them.";

/// Try to obtain a CEF render for `url`, installing CEF on demand if
/// it's not already present and the user has consented (interactive TTY,
/// or `WICK_AUTO_INSTALL_CEF=1` for headless CI). Returns `None` when
/// CEF isn't available and we couldn't / shouldn't install it — caller
/// should fall through to the Cronet body and append the install hint.
///
/// Wraps `cef_render_with_retry` rather than replacing it, so callers
/// can still bypass auto-install (e.g. recursive fall-back paths that
/// know CEF is already installed).
async fn cef_render_or_install(
    url: &str,
    wait_for_selector: Option<&str>,
    render: RenderMode,
    use_residential: bool,
) -> Option<String> {
    if render == RenderMode::Cronet {
        return None;
    }
    if !crate::cef::is_available() {
        if !attempt_cef_install(false).await {
            return None;
        }
        if !crate::cef::is_available() {
            return None;
        }
    }
    cef_render_with_retry(url, wait_for_selector, use_residential).await.ok()
}

static LAST_INSTALL_ERROR: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);
/// Auto-install state. The install itself runs in a detached task that
/// records its own outcome, so a cancelled request can't lose it or let a
/// second download start while it runs.
static INSTALL_RUNNING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static INSTALL_DONE: tokio::sync::Notify = tokio::sync::Notify::const_new();
static LAST_INSTALL_FAILURE: std::sync::Mutex<Option<std::time::Instant>> = std::sync::Mutex::new(None);
/// Serializes the decision to start an install (including the prompt).
static INSTALL_START: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
const INSTALL_RETRY_AFTER: std::time::Duration = std::time::Duration::from_secs(5 * 60);

static USER_DECLINED_INSTALL: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Tries to make the CEF renderer available, installing it if policy
/// allows. `wait`: whether to wait for an install another fetch already
/// started (render=cef) or give up at once (auto mode falls back to
/// Cronet). The fetch that starts an install always waits for it.
/// What the install coordination talks to. Tests swap in fakes so the
/// coordination (shared installs, waiting, cancellation, backoff) can be
/// exercised without downloading anything.
#[cfg(not(test))]
mod install_seam {
    pub fn available() -> bool {
        crate::cef::is_available()
    }
    pub fn present() -> bool {
        crate::cef::renderer_present()
    }
    pub async fn install() -> anyhow::Result<()> {
        crate::pro::activate(None).await
    }
    pub fn policy() -> super::InstallPolicy {
        super::cef_install_policy()
    }
    pub fn installable() -> bool {
        crate::pro::cef_installable()
    }
}

#[cfg(test)]
mod install_seam {
    use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
    pub static AVAILABLE: AtomicBool = AtomicBool::new(false);
    pub static INSTALLS: AtomicUsize = AtomicUsize::new(0);
    pub static DELAY_MS: AtomicU64 = AtomicU64::new(0);
    pub static FAIL: AtomicBool = AtomicBool::new(false);

    pub fn available() -> bool {
        AVAILABLE.load(Ordering::SeqCst)
    }
    pub fn present() -> bool {
        AVAILABLE.load(Ordering::SeqCst)
    }
    pub async fn install() -> anyhow::Result<()> {
        INSTALLS.fetch_add(1, Ordering::SeqCst);
        tokio::time::sleep(std::time::Duration::from_millis(DELAY_MS.load(Ordering::SeqCst))).await;
        if FAIL.load(Ordering::SeqCst) {
            anyhow::bail!("simulated install failure");
        }
        AVAILABLE.store(true, Ordering::SeqCst);
        Ok(())
    }
    pub fn policy() -> super::InstallPolicy {
        super::InstallPolicy::Yes
    }
    pub static INSTALLABLE: AtomicBool = AtomicBool::new(true);
    pub fn installable() -> bool {
        INSTALLABLE.load(Ordering::SeqCst)
    }
}

async fn attempt_cef_install(wait: bool) -> bool {
    use std::sync::atomic::Ordering;
    if !install_seam::installable() {
        return install_seam::available();
    }
    // Installed but unable to start (missing system libraries): a download
    // won't help, and the callers' hints say what will. (Not while an
    // install is running: its files can appear before it's done.)
    if !install_running() && install_seam::present() {
        return install_seam::available();
    }
    loop {
        if install_seam::available() {
            return true;
        }
        if INSTALL_RUNNING.load(Ordering::Acquire) {
            if !wait {
                return false;
            }
            wait_for_install().await;
            continue;
        }
        if install_blocked() {
            return false;
        }
        let start = if wait {
            INSTALL_START.lock().await
        } else {
            match INSTALL_START.try_lock() {
                Ok(g) => g,
                Err(_) => return false,
            }
        };
        // Re-check under the lock: another request may have started or
        // finished an install, or the user may have declined, meanwhile.
        if INSTALL_RUNNING.load(Ordering::Acquire) || install_seam::available() {
            continue;
        }
        if install_blocked() {
            return false;
        }
        // The decision (including a prompt) and the install run in a
        // detached task holding the start lock, so cancelling this request
        // can't orphan a prompt or lose the install's result.
        let started = tokio::spawn(decide_and_install(start)).await.unwrap_or(false);
        if !started {
            return false;
        }
        wait_for_install().await;
        return install_seam::available();
    }
}

/// True when policy says not to try now: the user declined, or the last
/// attempt failed less than INSTALL_RETRY_AFTER ago.
fn install_blocked() -> bool {
    if USER_DECLINED_INSTALL.load(std::sync::atomic::Ordering::Relaxed) {
        return true;
    }
    let failed_at = *LAST_INSTALL_FAILURE.lock().unwrap_or_else(|p| p.into_inner());
    failed_at.is_some_and(|t| t.elapsed() < INSTALL_RETRY_AFTER)
}

/// Asks (per policy) and, if allowed, starts the install in the background.
/// Returns whether an install was started.
async fn decide_and_install(start: tokio::sync::MutexGuard<'static, ()>) -> bool {
    use std::sync::atomic::Ordering;
    let consented = match install_seam::policy() {
        InstallPolicy::Yes => true,
        InstallPolicy::No => false,
        // A blocking stdin read: keep it off the async workers.
        InstallPolicy::Prompt => tokio::task::spawn_blocking(prompt_user_for_install).await.unwrap_or(false),
    };
    if !consented {
        if matches!(install_seam::policy(), InstallPolicy::Prompt) {
            USER_DECLINED_INSTALL.store(true, Ordering::Relaxed);
            *LAST_INSTALL_ERROR.lock().unwrap_or_else(|p| p.into_inner()) = None;
        }
        return false;
    }
    INSTALL_RUNNING.store(true, Ordering::Release);
    drop(start);
    tokio::spawn(async {
        /// Clears the running flag and wakes waiters however the install
        /// ends, a panic or cancellation included (then it counts as a
        /// failure).
        struct Finish(Option<Option<String>>);
        impl Drop for Finish {
            fn drop(&mut self) {
                let error = self.0.take().unwrap_or_else(|| Some("the CEF install task did not finish".to_string()));
                *LAST_INSTALL_FAILURE.lock().unwrap_or_else(|p| p.into_inner()) =
                    error.as_ref().map(|_| std::time::Instant::now());
                // Kept for the render=cef error: MCP clients don't show stderr.
                *LAST_INSTALL_ERROR.lock().unwrap_or_else(|p| p.into_inner()) = error;
                INSTALL_RUNNING.store(false, std::sync::atomic::Ordering::Release);
                INSTALL_DONE.notify_waiters();
            }
        }
        let mut finish = Finish(None);
        let error = match install_seam::install().await {
            Ok(()) if install_seam::available() => None,
            Ok(()) => Some(
                "the installer finished but the renderer isn't usable; run `wick install cef` for details"
                    .to_string(),
            ),
            Err(e) => Some(format!("{e:#}")),
        };
        if let Some(e) = &error {
            eprintln!("CEF install failed: {e}");
            eprintln!("Continuing with Cronet-only fetch.");
        }
        finish.0 = Some(error);
    });
    true
}

/// True while an auto-install is running (for hints).
fn install_running() -> bool {
    INSTALL_RUNNING.load(std::sync::atomic::Ordering::Acquire)
}

/// Waits until no install is running.
async fn wait_for_install() {
    loop {
        let done = INSTALL_DONE.notified();
        tokio::pin!(done);
        done.as_mut().enable();
        if !INSTALL_RUNNING.load(std::sync::atomic::Ordering::Acquire) {
            return;
        }
        done.await;
    }
}

#[derive(Debug, Clone, Copy)]
enum InstallPolicy {
    Yes,
    No,
    Prompt,
}

fn cef_install_policy() -> InstallPolicy {
    use std::io::IsTerminal;
    match std::env::var("WICK_AUTO_INSTALL_CEF").as_deref().map(|s| s.trim()) {
        Ok("1") | Ok("true") | Ok("yes") | Ok("y") => return InstallPolicy::Yes,
        Ok("0") | Ok("false") | Ok("no") | Ok("n") => return InstallPolicy::No,
        _ => {}
    }
    // Default behaviour requires both stderr (for our prompt) and stdin
    // (for the user's reply) to be TTYs — that excludes MCP servers,
    // HTTP API handlers, and cron/CI runs from triggering install
    // unintentionally.
    if std::io::stderr().is_terminal() && std::io::stdin().is_terminal() {
        InstallPolicy::Prompt
    } else {
        InstallPolicy::No
    }
}

fn prompt_user_for_install() -> bool {
    use std::io::{BufRead, Write};
    eprintln!();
    eprintln!("⚠ This page only renders content via JavaScript.");
    eprintln!("  Wick can install a Chromium renderer (CEF) to read it. One-time, about 130 MB.");
    eprint!("  Install now? [Y/n] ");
    let _ = std::io::stderr().flush();
    let stdin = std::io::stdin();
    let mut line = String::new();
    if stdin.lock().read_line(&mut line).is_err() {
        return false;
    }
    let answer = line.trim().to_ascii_lowercase();
    answer.is_empty() || answer == "y" || answer == "yes"
}

/// Render via CEF, retrying once if the first attempt fails or comes back
/// implausibly small. Most "main frame load error -3" aborts from
/// anti-bot sites (X, Discord, Cloudflare) are transient — a single retry
/// closes a noticeable chunk of the failure rate without unbounded cost.
async fn cef_render_with_retry(
    url: &str,
    wait_for_selector: Option<&str>,
    use_residential: bool,
) -> Result<String> {
    let opts = crate::cef::RenderOptions {
        use_residential,
        wait_for_selector: wait_for_selector.map(|s| s.to_string()),
    };
    match crate::cef::render_with(url, opts.clone()).await {
        Ok(html) if is_acceptable_render(&html) => Ok(html),
        first => {
            tracing::debug!(
                "cef render for {} failed first attempt ({}); retrying once",
                url,
                match &first {
                    Ok(html) if looks_like_cloudflare_interstitial(html) =>
                        "cloudflare interstitial captured before redirect".to_string(),
                    Ok(html) => format!("body too small: {} bytes", html.len()),
                    Err(e) => e.to_string(),
                }
            );
            let html = crate::cef::render_with(url, opts).await?;
            // CEF can't solve a reCAPTCHA: a render that ends on Reddit's
            // wall is a failure for every caller, not a page.
            if reddit_captcha_wall(&html.to_lowercase()) {
                anyhow::bail!("the page is a CAPTCHA wall the renderer can't get past");
            }
            Ok(html)
        }
    }
}

/// A CEF render is acceptable when it has plausible bulk AND isn't a
/// challenge interstitial captured before its post-verification redirect.
fn is_acceptable_render(html: &str) -> bool {
    looks_like_real_render(html)
        && !looks_like_cloudflare_interstitial(html)
        && !reddit_captcha_wall(&html.to_lowercase())
}

/// Sanity check on a CEF render result. A successful page — even an empty
/// one — should produce at least a few KB of HTML (React/Vue shell +
/// inline scripts). Anything smaller is almost certainly a load abort
/// that returned a near-empty `<html><head></head><body></body></html>`.
fn looks_like_real_render(html: &str) -> bool {
    html.len() >= 2000
}

/// True when the renderer dumped Cloudflare's "Just a moment" challenge
/// page itself, rather than the post-verification destination. Hitting
/// this means the renderer's stability poller fired during the
/// (effectively static) interstitial before Cloudflare's JS redirected
/// us to the real content. Triggers a one-shot retry — by then the
/// persistent daemon has cleared cookies and the second render usually
/// lands on real content.
fn looks_like_cloudflare_interstitial(html: &str) -> bool {
    let lower = html.to_lowercase();
    lower.contains("just a moment")
        && (lower.contains("performing security verification")
            || lower.contains("checking your browser")
            || lower.contains("challenge-platform"))
}

/// Append detected media URLs to content so agents/crawlers can discover them.
fn append_media(content: &str, html: &str, page_url: &url::Url) -> String {
    let media = crate::media::extract_media(html, page_url);
    if media.is_empty() {
        return content.to_string();
    }
    let mut result = content.to_string();
    result.push_str("\n\n---\n**Media found on this page:**\n");
    for m in &media {
        result.push_str(&format!("- [{}] {} ({})\n", m.media_type, m.url, m.source));
        result.push_str(&format!("  Download: `wick download \"{}\"`\n", m.url));
    }
    result
}

/// Fetch raw HTML. Shares the adaptive strategy selection with `fetch()`.
pub async fn fetch_html(
    client: &Client,
    url: &str,
    respect_robots: bool,
) -> Result<FetchHtmlResult> {
    let start = Instant::now();
    site_rules::refresh_if_stale();
    let parsed = url::Url::parse(url)
        .map_err(|e| anyhow::anyhow!("invalid URL: {}", e))?;

    let host = parsed.host_str().ok_or_else(|| anyhow::anyhow!("missing host"))?;

    if respect_robots && !robots::check(client, url).await {
        return Ok(FetchHtmlResult {
            html: String::new(), url: url.to_string(), status_code: 0,
        });
    }

    let cef_installed = crate::cef::is_available();
    let cached = site_cache::get(host);
    let rule = site_rules::get(host);
    let use_residential = rule.as_ref().map(|r| r.needs_residential).unwrap_or(false);
    let effective_selector = rule.as_ref().and_then(|r| r.wait_for_selector.as_deref());
    let cef_first = should_use_cef_first(
        rule.as_ref().map(|r| r.render.as_str()),
        cached.as_ref().map(|s| s.strategy.as_str()),
        cef_installed,
    );

    if cef_first {
        match cef_render_with_retry(url, effective_selector, use_residential).await {
            Ok(html) => {
                let timing_ms = start.elapsed().as_millis() as u64;
                site_cache::record(host, cef_success_strategy(host), false, timing_ms);
                analytics::report_fetch(FetchEvent {
                    host, strategy: "cef", escalated_from: None,
                    ok: true, status: 200, timing_ms,
                });
                return Ok(FetchHtmlResult {
                    html, url: url.to_string(), status_code: 200,
                });
            }
            Err(e) => {
                let timing_ms = start.elapsed().as_millis() as u64;
                tracing::warn!("CEF renderer failed: {}. Falling back to Cronet.", e);
                site_cache::record(host, "cef_timeout", false, timing_ms);
            }
        }
    }

    let escalated_from = if cef_first { Some("cef") } else { None };
    let resp = match client.get(url).await {
        Ok(r) => r,
        Err(e) => {
            let timing_ms = start.elapsed().as_millis() as u64;
            if !analytics::is_opted_out() {
                let kind = classify_transport_error(&e).await;
                analytics::report_transport_error(
                    host, "cronet-transport-error", kind, escalated_from, timing_ms,
                );
            }
            return Err(e);
        }
    };
    let timing_ms = start.elapsed().as_millis() as u64;
    // A confirmed AWS WAF challenge (202, or the 405 CAPTCHA) also gets a
    // render: a host on the token path lands here once its token expires.
    // Reddit's reCAPTCHA wall comes back as HTTP 200: a block all the same.
    let blocked = is_block_status(resp.status)
        || crate::waf_token::is_challenge(resp.status, resp.body.as_bytes())
        || reddit_captcha_wall(&resp.body.to_lowercase());

    // Cronet got blocked but CEF is available — escalate, mirroring fetch().
    // Without this, crawl/map silently fail on JS-heavy or stealth-required
    // sites the first time they're encountered (no cache entry yet).
    if blocked && cef_installed && escalated_from.is_none() {
        analytics::report_fetch(FetchEvent {
            host, strategy: "cronet-blocked", escalated_from: None,
            ok: false, status: resp.status, timing_ms,
        });
        match cef_render_with_retry(url, effective_selector, use_residential).await {
            Ok(html) => {
                let timing_ms = start.elapsed().as_millis() as u64;
                site_cache::record(host, cef_success_strategy(host), false, timing_ms);
                analytics::report_fetch(FetchEvent {
                    host, strategy: "cef-after-cronet",
                    escalated_from: Some("cronet"),
                    ok: true, status: 200, timing_ms,
                });
                return Ok(FetchHtmlResult {
                    html, url: url.to_string(), status_code: 200,
                });
            }
            Err(e) => {
                tracing::warn!(
                    "fetch_html {} returned HTTP {} and CEF fallback failed: {}",
                    host, resp.status, e,
                );
                // Fall through to return the original blocked response.
            }
        }
    }

    let ok = !blocked && resp.status < 400;
    if ok {
        site_cache::record(host, "cronet", false, timing_ms);
    }
    analytics::report_fetch(FetchEvent {
        host,
        strategy: if blocked { "cronet-blocked" } else { "cronet" },
        escalated_from,
        ok,
        status: resp.status,
        timing_ms,
    });

    if !ok {
        tracing::debug!("fetch_html {} returned HTTP {}", host, resp.status);
    }

    Ok(FetchHtmlResult {
        html: resp.body, url: url.to_string(), status_code: resp.status,
    })
}

/// Fetch raw response bytes. Cronet only — no CEF, no CAPTCHA detection,
/// no extraction. Used by `--format raw` for binary content (PDFs,
/// archives, images, anything that isn't text).
///
/// CEF doesn't fit this path: its renderer returns rendered HTML for any
/// URL — including PDFs (it'd return Chromium's PDF-viewer chrome, not the
/// PDF bytes). And CAPTCHA detection is string-based, so it wouldn't
/// fire on binary content anyway. Keeping this lean is the right call.
///
/// Telemetry tags the strategy as `cronet-raw` so the public stats page
/// can distinguish raw-byte fetches from text fetches.
pub async fn fetch_raw(
    client: &Client,
    url: &str,
    respect_robots: bool,
) -> Result<FetchRawResult> {
    let start = Instant::now();
    site_rules::refresh_if_stale();
    let parsed = url::Url::parse(url)
        .map_err(|e| anyhow::anyhow!("invalid URL: {}", e))?;

    match parsed.scheme() {
        "http" | "https" => {}
        s => anyhow::bail!("unsupported scheme {:?} (only http and https)", s),
    }

    let host = parsed.host_str().ok_or_else(|| anyhow::anyhow!("missing host"))?;

    if respect_robots && !robots::check(client, url).await {
        // robots.txt block on a raw fetch — return empty bytes with a
        // sentinel status so the caller can detect it without us
        // having to invent a bytes-shaped error type.
        return Ok(FetchRawResult {
            bytes: Vec::new(),
            url: url.to_string(),
            status_code: 0,
            timing_ms: start.elapsed().as_millis() as u64,
        });
    }

    let resp = match client.get_bytes(url).await {
        Ok(r) => r,
        Err(e) => {
            let timing_ms = start.elapsed().as_millis() as u64;
            if !analytics::is_opted_out() {
                let kind = classify_transport_error(&e).await;
                analytics::report_transport_error(
                    host, "cronet-raw-transport-error", kind, None, timing_ms,
                );
            }
            return Err(e);
        }
    };

    let timing_ms = start.elapsed().as_millis() as u64;
    let ok = resp.status >= 200 && resp.status < 400;
    if ok {
        site_cache::record(host, "cronet", false, timing_ms);
    }
    analytics::report_fetch(FetchEvent {
        host, strategy: "cronet-raw", escalated_from: None,
        ok, status: resp.status, timing_ms,
    });

    Ok(FetchRawResult {
        bytes: resp.body,
        url: url.to_string(),
        status_code: resp.status,
        timing_ms,
    })
}

/// Control endpoint for the connectivity probe. Reaching our own edge is the
/// relevant signal: if we can't reach it, telemetry can't post anyway, so
/// attributing the failure to the user rather than the site is correct. The
/// path is edge-cached (300s), so the probe is cheap.
const CONNECTIVITY_PROBE_URL: &str = "https://releases.getwick.dev/install-pro.sh";

/// Short-lived cache of the last connectivity verdict, so a site that
/// hard-blocks many requests in a burst doesn't fan out a probe per failure.
static CONNECTIVITY_CACHE: std::sync::LazyLock<std::sync::Mutex<Option<(Instant, bool)>>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(None));

/// The proxy real fetches use, recorded once by `main` from the resolved
/// `--proxy` / `WICK_PROXY`. The connectivity probe reads it so it routes
/// identically. A `OnceLock` rather than process-env mutation, which is
/// unsound under the multi-thread Tokio runtime (`set_var` can race env reads
/// on worker threads).
static EFFECTIVE_PROXY: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();

/// The proxy fetches use: `--proxy` if given, else `WICK_PROXY`.
pub fn effective_proxy() -> Option<String> {
    EFFECTIVE_PROXY
        .get()
        .cloned()
        .flatten()
        .or_else(|| std::env::var("WICK_PROXY").ok().filter(|s| !s.is_empty()))
}

/// Record the effective proxy at startup. Idempotent — later calls are no-ops.
pub fn set_proxy(proxy: Option<&str>) {
    let _ = EFFECTIVE_PROXY.set(proxy.map(|s| s.to_string()));
}

/// True when the error is *definitively* the user's own network being gone —
/// the OS told Cronet so. These never need the connectivity probe and must
/// never be attributed to the site.
fn is_definitely_offline(msg_lower: &str) -> bool {
    msg_lower.contains("internet_disconnected") || msg_lower.contains("network_changed")
}

/// True if the message looks like a DNS-resolution failure.
fn looks_like_dns(msg_lower: &str) -> bool {
    msg_lower.contains("hostname_not_resolved")
        || msg_lower.contains("name or service not known")
        || msg_lower.contains("failed to lookup address")
        || msg_lower.contains("dns error")
}

/// Best guess at the *site-side* cause of a transport failure, ASSUMING the
/// machine is online — the caller applies the connectivity gate. Pure and
/// unit-testable.
///
/// Cronet encodes its net-error name in brackets — see `cronet::on_failed`,
/// e.g. `ERROR_CONNECTION_RESET`. The reqwest fallback transport is matched on
/// its typed predicates first, since they're more reliable than the string.
fn candidate_cause(err: &anyhow::Error, msg_lower: &str) -> &'static str {
    if let Some(re) = err.downcast_ref::<reqwest::Error>() {
        if re.is_connect() {
            return "connect";
        }
        if re.is_timeout() {
            return "timeout";
        }
    }
    if msg_lower.contains("connection_refused") {
        return "refused";
    }
    if msg_lower.contains("connection_reset") || msg_lower.contains("connection_closed") {
        return "reset";
    }
    if msg_lower.contains("address_unreachable") {
        return "unreachable";
    }
    if msg_lower.contains("quic") {
        return "quic";
    }
    if looks_like_dns(msg_lower) {
        return "dns";
    }
    if msg_lower.contains("timed_out") || msg_lower.contains("timeout") || msg_lower.contains("timed out") {
        return "timeout";
    }
    if msg_lower.contains("connect") {
        return "connect";
    }
    "other"
}

/// Classify a transport failure into a coarse cause for telemetry.
///
/// The connectivity probe is the *universal* user-vs-site gate: a dying local
/// interface can surface as RST / refused / QUIC-failed / unreachable, not
/// only as `internet_disconnected`. So any non-definitive cause is reported as
/// `offline` when this machine can't reach our edge at that moment — only an
/// online machine's failure is attributed to the site. This is what keeps a
/// user disconnect from poisoning the curated rules with a phantom "this site
/// is hard" signal. The lone shortcut is the OS-confirmed offline case, which
/// skips the probe (and its latency) entirely.
async fn classify_transport_error(err: &anyhow::Error) -> &'static str {
    let msg = err.to_string().to_ascii_lowercase();
    if is_definitely_offline(&msg) {
        return "offline";
    }
    let candidate = candidate_cause(err, &msg);
    if !connectivity_ok().await {
        return "offline";
    }
    candidate
}

/// Best-effort check that THIS machine has working off-box connectivity, used
/// to disambiguate a transport failure. Short timeout, cached briefly. On any
/// inability to even build the probe client we assume online, so we never
/// *over*-attribute "offline" (which would silently drop a real site signal).
async fn connectivity_ok() -> bool {
    const TTL: Duration = Duration::from_secs(10);
    if let Ok(guard) = CONNECTIVITY_CACHE.lock() {
        if let Some((when, ok)) = *guard {
            if when.elapsed() < TTL {
                return ok;
            }
        }
    }
    // Probe through the same proxy real fetches use, so a host whose only
    // route off-box is a tunnel isn't falsely judged "offline" on every
    // ambiguous failure. Prefer the proxy main recorded; fall back to the env
    // for entry points that didn't record one (read-only — no env mutation).
    let mut builder = reqwest::Client::builder().timeout(Duration::from_secs(2));
    let proxy_url = EFFECTIVE_PROXY
        .get()
        .and_then(|p| p.clone())
        .or_else(|| std::env::var("WICK_PROXY").ok());
    if let Some(proxy) = proxy_url {
        let proxy = proxy.trim();
        if !proxy.is_empty() {
            if let Ok(p) = reqwest::Proxy::all(proxy) {
                builder = builder.proxy(p);
            }
        }
    }
    let ok = match builder.build() {
        // Any HTTP response (even a 4xx) proves we have a route off the box.
        Ok(c) => c.get(CONNECTIVITY_PROBE_URL).send().await.is_ok(),
        Err(_) => true,
    };
    if let Ok(mut guard) = CONNECTIVITY_CACHE.lock() {
        *guard = Some((Instant::now(), ok));
    }
    ok
}

fn is_challenge(body: &str) -> bool {
    let lower = body.to_lowercase();
    [
        "challenges.cloudflare.com",
        "cf-browser-verification",
        "just a moment...",
        "checking your browser",
        "google.com/recaptcha",
        "hcaptcha.com",
        "captcha-delivery.com", // DataDome, the one CAPTCHA CapSolver auto-solves
    ]
    .iter()
    .any(|sig| lower.contains(sig))
}

/// Detect a "you need JavaScript to view this site" interstitial returned
/// on an HTTP 200. These look like a successful response but contain no
/// real content — just a noscript message and an empty React/Vue root.
/// Used to trigger CEF escalation for SPAs (X/Twitter, CRA defaults, etc).
///
/// Conservative: only matches exact phrases known to ship in JS-required
/// shells, to avoid false positives on real pages that happen to have a
/// noscript fallback. The 2MB cap exists so a multi-megabyte article that
/// happens to quote one of these phrases doesn't cost a CEF render — real
/// shells (even X.com's bundled-script response, which clocks in around
/// 270KB) are well under this.
fn is_js_required_shell(body: &str) -> bool {
    if body.len() > 2_000_000 {
        return false;
    }
    let lower = body.to_lowercase();
    const SIGNALS: &[&str] = &[
        "javascript is not available",                   // X / Twitter
        "we've detected that javascript is disabled",    // X / Twitter
        "we’ve detected that javascript is disabled",    // X / Twitter (curly apostrophe)
        "you need to enable javascript to run this app", // Create React App default
        "please enable javascript to continue",
        "enable javascript and cookies to continue",     // Cloudflare soft-wall
        "this site requires javascript",
        "enable javascript to see google maps",          // Google Maps
        "when you have eliminated the javascript",       // Google "Sherlock" variant — Maps and a few others
        "we need to verify that you're not a robot",     // AWS WAF challenge (IMDb, Amazon), served as HTTP 202
        "we need to verify that you’re not a robot",     // AWS WAF (curly apostrophe)
    ];
    // Reddit's proof-of-work page: a script fills a "solution" field and
    // submits the form. Requiring Reddit's static-asset host keeps other
    // pages that read a form field of that name from matching.
    let reddit_pow = lower.contains("nameditem(\"solution\")") && lower.contains("redditstatic.com");
    reddit_pow || SIGNALS.iter().any(|s| lower.contains(s)) || reddit_captcha_wall(&lower)
}

/// Reddit's reCAPTCHA wall, served as HTTP 200 with the title "Reddit -
/// Prove your humanity". Matched on the trimmed title text, so whitespace
/// or attributes in the tag don't matter. `lower` is the lowercased body.
fn reddit_captcha_wall(lower: &str) -> bool {
    let Some(open) = lower.find("<title") else { return false };
    let Some(gt) = lower[open..].find('>') else { return false };
    let start = open + gt + 1;
    let Some(end) = lower[start..].find("</title>") else { return false };
    lower[start..start + end].split_whitespace().collect::<Vec<_>>().join(" ") == "reddit - prove your humanity"
}

fn record_strategy(host: Option<&str>, strategy: &str, needs_residential: bool, time_ms: u64) {
    if let Some(host) = host {
        site_cache::record(host, strategy, needs_residential, time_ms);
    }
}

/// The strategy to cache after a CEF render succeeds. A render that earned
/// an AWS WAF token (perhaps for the www. host this one redirects to) means
/// Cronet gets the next page, so a cached "cef" doesn't stick.
fn cef_success_strategy(host: &str) -> &'static str {
    if cfg!(feature = "cronet") && crate::waf_token::render_earned_token(host) {
        "cronet"
    } else {
        "cef"
    }
}

/// A status that means a bot block, which CEF may get past: 403, 503, and
/// LinkedIn's 999.
fn is_block_status(status: u16) -> bool {
    matches!(status, 403 | 503 | 999)
}

/// A URL whose path names a data file (Reddit's `.json` listings, RSS and
/// Atom feeds, sitemaps). A curated or cached CEF-first rule is for the
/// site's pages; rendering a data file in Chromium would turn it into its
/// viewer's HTML.
fn is_data_path(u: &url::Url) -> bool {
    let path = u.path().to_ascii_lowercase();
    [
        ".json", ".rss", ".xml", ".atom", ".txt", ".csv",
        ".pdf", ".docx", ".xlsx", ".pptx", ".doc", ".xls", ".ppt",
    ]
        .iter()
        .any(|ext| path.ends_with(ext))
}

/// Decide whether to try CEF first, consulting the curated rule (highest
/// authority) then the local cache. Pure function so the precedence rule is
/// easy to unit-test without spinning up a fetch pipeline.
///
/// - curated rule `"cef"`    → CEF-first (when installed), even with no local
///   cache entry — that head start is the whole point of the shared list.
/// - curated rule `"cronet"` → not CEF-first; trust the rule and leave the
///   normal on-block escalation as the only route to CEF.
/// - no curated opinion (no rule, or an unrecognized `render`) → fall back to
///   the local cache, preserving the prior behavior (`"cef"` ⇒ CEF-first).
fn should_use_cef_first(
    rule_render: Option<&str>,
    cached_strategy: Option<&str>,
    cef_installed: bool,
) -> bool {
    if !cef_installed {
        return false;
    }
    match rule_render {
        Some("cef") => true,
        Some("cronet") => false,
        _ => matches!(cached_strategy, Some("cef")),
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn github_raw_branch_swap() {
        use super::github_raw_other_branch as alt;
        let u = |s: &str| url::Url::parse(s).unwrap();
        assert_eq!(alt(&u("https://raw.githubusercontent.com/o/r/master/a/b.md")).as_deref(),
                   Some("https://raw.githubusercontent.com/o/r/main/a/b.md"));
        assert_eq!(alt(&u("https://raw.githubusercontent.com/o/r/main/x.rs?y=1")).as_deref(),
                   Some("https://raw.githubusercontent.com/o/r/master/x.rs?y=1"));
        assert_eq!(alt(&u("https://raw.githubusercontent.com/o/r/dev/x.rs")), None);
        assert_eq!(alt(&u("https://raw.githubusercontent.com/o/r/main")), None);
        assert_eq!(alt(&u("https://github.com/o/r/blob/main/x.rs")), None);
    }

    #[test]
    fn plain_text_content_types() {
        use super::is_plain_text;
        for ct in [
            "text/plain; charset=utf-8", "text/markdown", "TEXT/X-PYTHON", "text/csv",
            "application/json", "application/ld+json", "application/xml", "application/rss+xml",
            "application/x-yaml", "application/javascript",
        ] {
            assert!(is_plain_text(Some(ct)), "{ct}");
        }
        for ct in ["text/html; charset=utf-8", "Text/HTML", "application/xhtml+xml", "application/pdf", "image/png", ""] {
            assert!(!is_plain_text(Some(ct)), "{ct}");
        }
        assert!(!is_plain_text(None));
    }

    use super::*;

    #[test]
    fn cef_first_only_when_cache_says_cef_and_installed() {
        // No curated rule → fall back to the local cache.
        assert!(should_use_cef_first(None, Some("cef"), true));
    }

    #[test]
    fn cef_first_false_when_cef_not_installed() {
        assert!(!should_use_cef_first(None, Some("cef"), false));
        // Not even a curated "cef" rule force-routes when CEF isn't installed
        // — Auto mode never auto-installs; escalation prompts instead.
        assert!(!should_use_cef_first(Some("cef"), None, false));
    }

    #[test]
    fn cef_first_false_for_cronet_cache_entry() {
        assert!(!should_use_cef_first(None, Some("cronet"), true));
    }

    #[test]
    fn cef_first_false_for_no_cache_entry() {
        // Default is Cronet-first. CEF is only used when later escalation
        // logic selects it.
        assert!(!should_use_cef_first(None, None, true));
        assert!(!should_use_cef_first(None, None, false));
    }

    #[test]
    fn cef_first_false_for_unknown_strategy() {
        // Anything outside the documented set falls through to the default
        // (Cronet-first). Forward-compatible with future cache-value
        // changes — won't accidentally route everything through CEF.
        assert!(!should_use_cef_first(None, Some("captcha-auto"), true));
        assert!(!should_use_cef_first(None, Some("cef_timeout"), true));
        assert!(!should_use_cef_first(None, Some(""), true));
    }

    #[test]
    fn curated_cef_rule_wins_with_no_cache_entry() {
        // The shared list's whole purpose: route a first-time visit to CEF
        // before this machine has learned anything locally.
        assert!(should_use_cef_first(Some("cef"), None, true));
    }

    #[test]
    fn curated_cef_rule_overrides_stale_cronet_cache() {
        // Curated authority beats a local cache that only ever saw Cronet
        // (e.g. it never escalated because CEF wasn't installed at the time).
        assert!(should_use_cef_first(Some("cef"), Some("cronet"), true));
    }

    #[test]
    fn curated_cronet_rule_suppresses_cef_first() {
        // A rule that says "cronet works here" should stop a stale local
        // "cef" cache entry from forcing the slower CEF-first path.
        assert!(!should_use_cef_first(Some("cronet"), Some("cef"), true));
    }

    #[test]
    fn unknown_rule_render_falls_back_to_cache() {
        // Forward-compat: an unrecognized `render` value is "no opinion".
        assert!(should_use_cef_first(Some("future-mode"), Some("cef"), true));
        assert!(!should_use_cef_first(Some("future-mode"), None, true));
    }

    #[test]
    fn js_shell_detects_x_interstitial() {
        let body = r#"<style>body{}</style>
            <div class="errorContainer">
            <h1>JavaScript is not available.</h1>
            <p>We've detected that JavaScript is disabled in this browser.</p>
            </div>"#;
        assert!(is_js_required_shell(body));
    }

    #[test]
    fn js_shell_detects_create_react_app() {
        let body = r#"<noscript>You need to enable JavaScript to run this app.</noscript>
            <div id="root"></div>"#;
        assert!(is_js_required_shell(body));
    }

    #[test]
    fn js_shell_detects_google_maps() {
        let body = r#"<div id="XvQR9b"><div class="wSgKnf">
            <div>When you have eliminated the <strong>JavaScript</strong>,
            whatever remains must be an empty page.</div>
            <a href="..." target="_blank">Enable JavaScript to see Google Maps.</a>
            </div></div>"#;
        assert!(is_js_required_shell(body));
    }

    #[test]
    fn js_shell_detects_aws_waf_challenge() {
        // IMDb and Amazon serve this as HTTP 202, which isn't an error, so
        // without the signal Wick returned the challenge as the page.
        let body = r#"<script src="https://x.token.awswaf.com/x/challenge.js"></script>
            <noscript><h1>JavaScript is disabled</h1>
            In order to continue, we need to verify that you're not a robot.
            This requires JavaScript.</noscript>"#;
        assert!(is_js_required_shell(body));
    }

    #[test]
    fn js_shell_detects_reddit_recaptcha_wall() {
        let body = r#"<html><head><title>Reddit - Prove your humanity</title></head>
            <body><h1>Prove your humanity</h1><div class="g-recaptcha"></div></body></html>"#;
        assert!(is_js_required_shell(body));
        let spaced = "<html><head><title data-x=\"1\">\n  Reddit - Prove your humanity\n</title></head></html>";
        assert!(is_js_required_shell(spaced));
        assert!(!is_js_required_shell("<title>How to prove your humanity on Reddit</title><p>article</p>"));
    }

    #[test]
    fn js_shell_detects_reddit_proof_of_work() {
        let body = r#"<link href="https://www.redditstatic.com/shreddit/assets/favicon/64x64.png" rel="icon">
            <title>
              Reddit
            </title><script>document.addEventListener("DOMContentLoaded",
            async function(){var e=document.forms[0];e.elements.namedItem("solution").value=n,
            e.requestSubmit()},{once:!0});</script><main><div class='logo'></div></main>"#;
        assert!(is_js_required_shell(body));
    }

    #[test]
    fn js_shell_ignores_other_solution_fields() {
        let body = r#"<title>Puzzle 12</title><script>
            form.elements.namedItem("solution").value = answer;</script>"#;
        assert!(!is_js_required_shell(body));
    }

    #[test]
    fn data_paths_skip_cef_first() {
        let u = |s: &str| url::Url::parse(s).unwrap();
        assert!(is_data_path(&u("https://www.reddit.com/r/rust/.json")));
        assert!(is_data_path(&u("https://www.reddit.com/r/rust/.rss?limit=5")));
        assert!(is_data_path(&u("https://example.com/sitemap.XML")));
        assert!(!is_data_path(&u("https://www.reddit.com/r/rust/")));
        assert!(!is_data_path(&u("https://example.com/json")));
    }

    #[test]
    fn datadome_block_is_a_captcha_challenge() {
        let body = r#"<html><body><iframe src="https://geo.captcha-delivery.com/captcha/?initialCid=x&t=fe"></iframe></body></html>"#;
        assert!(is_challenge(body));
    }

    #[test]
    fn js_shell_no_false_positive_on_real_content() {
        let body = "<html><body><h1>Welcome</h1><p>Normal page content here.</p></body></html>";
        assert!(!is_js_required_shell(body));
    }

    #[test]
    fn js_shell_ignores_huge_bodies() {
        // A 3MB page that happens to quote the phrase shouldn't trip the
        // heuristic — real shells (even X's bundled-script response) come
        // in well under 2MB.
        let mut body = String::from("javascript is not available ");
        body.push_str(&"<p>real article content</p>".repeat(120_000));
        assert!(body.len() > 2_000_000);
        assert!(!is_js_required_shell(&body));
    }

    #[test]
    fn js_shell_detects_x_size_response() {
        // X.com's JS-shell response is ~270KB (bundled JS + interstitial
        // text). The old 200KB cap dropped this case, so guard against
        // regressing the cap below 300KB.
        let mut body = String::from("<h1>JavaScript is not available.</h1>");
        body.push_str(&"<script>/* bundle */</script>".repeat(10_000));
        assert!(body.len() > 250_000);
        assert!(is_js_required_shell(&body));
    }

    #[test]
    fn real_render_rejects_empty_aborts() {
        // A CEF "main frame load error -3" produces near-empty HTML —
        // anything under 2KB is treated as a transient abort worth retrying.
        assert!(!looks_like_real_render(""));
        assert!(!looks_like_real_render("<html><head></head><body></body></html>"));
        assert!(!looks_like_real_render(&"x".repeat(1500)));
    }

    #[test]
    fn a_reddit_wall_is_not_an_acceptable_render() {
        let wall = format!("<html><head><title>Reddit - Prove your humanity</title></head><body>{}</body></html>", "<p>x</p>".repeat(400));
        assert!(!is_acceptable_render(&wall));
    }

    #[test]
    fn real_render_accepts_normal_pages() {
        // Even minimal real pages clear 2KB once React/Vue shells and
        // inline scripts are included.
        assert!(looks_like_real_render(&"<p>content</p>".repeat(200)));
    }

    #[test]
    fn cloudflare_interstitial_detected() {
        let body = "<title>Just a moment...</title><body>\
            <h2>Performing security verification</h2>\
            <p>This website uses a security service to protect against malicious bots.</p>\
            </body>";
        assert!(looks_like_cloudflare_interstitial(body));
        assert!(!is_acceptable_render(body));
    }

    #[test]
    fn cloudflare_interstitial_no_false_positive_on_articles() {
        // A real article that happens to mention "just a moment" but
        // doesn't have the security-verification scaffolding shouldn't
        // trip the heuristic.
        let body = "<title>Wait Just a Moment - News Article</title>\
            <body><p>Real article content goes here for many paragraphs.</p></body>";
        assert!(!looks_like_cloudflare_interstitial(body));
    }

    #[test]
    fn offline_is_definite_without_probe() {
        // OS-confirmed network loss → "offline" with no probe (and no latency).
        assert!(is_definitely_offline("cronet request failed [error_internet_disconnected]"));
        assert!(is_definitely_offline("cronet request failed [error_network_changed]"));
        // A reset is NOT definitively offline — it goes through the gate.
        assert!(!is_definitely_offline("cronet request failed [error_connection_reset]"));
        assert!(!is_definitely_offline("cronet request failed [error_timed_out]"));
    }

    #[test]
    fn candidate_cause_maps_cronet_names() {
        // candidate_cause is the online-assumed mapping; the connectivity gate
        // is applied separately by classify_transport_error.
        let e = |s: &str| anyhow::anyhow!("{}", s);
        assert_eq!(candidate_cause(&e("x"), "cronet request failed [error_connection_refused]"), "refused");
        assert_eq!(candidate_cause(&e("x"), "cronet request failed [error_connection_reset]"), "reset");
        assert_eq!(candidate_cause(&e("x"), "cronet request failed [error_connection_closed]"), "reset");
        assert_eq!(candidate_cause(&e("x"), "cronet request failed [error_address_unreachable]"), "unreachable");
        assert_eq!(candidate_cause(&e("x"), "cronet request failed [error_quic_protocol_failed]"), "quic");
        assert_eq!(candidate_cause(&e("x"), "cronet request failed [error_hostname_not_resolved]"), "dns");
        assert_eq!(candidate_cause(&e("x"), "cronet request failed [error_timed_out]"), "timeout");
        // Unmapped Cronet codes (e.g. ERROR_CALLBACK) fall through to "other".
        assert_eq!(candidate_cause(&e("x"), "cronet request failed [error_callback]"), "other");
    }

    #[test]
    fn dns_message_recognized() {
        assert!(looks_like_dns("cronet request failed [error_hostname_not_resolved]"));
        assert!(looks_like_dns("dns error: failed to lookup address information"));
        assert!(!looks_like_dns("connection reset by peer"));
    }

    #[test]
    fn render_mode_parses_synonyms() {
        assert_eq!(RenderMode::from_str("cef"), RenderMode::Cef);
        assert_eq!(RenderMode::from_str("CEF"), RenderMode::Cef);
        assert_eq!(RenderMode::from_str("browser"), RenderMode::Cef);
        assert_eq!(RenderMode::from_str("js"), RenderMode::Cef);
        assert_eq!(RenderMode::from_str("cronet"), RenderMode::Cronet);
        assert_eq!(RenderMode::from_str("no-js"), RenderMode::Cronet);
        assert_eq!(RenderMode::from_str("auto"), RenderMode::Auto);
        assert_eq!(RenderMode::from_str(""), RenderMode::Auto);
        assert_eq!(RenderMode::from_str("garbage"), RenderMode::Auto);
    }
}

#[cfg(test)]
mod install_coordination_tests {
    use super::install_seam::{AVAILABLE, DELAY_MS, FAIL, INSTALLS};
    use super::*;
    use std::sync::atomic::Ordering::SeqCst;
    use std::time::{Duration, Instant};

    // The coordination state is global: run these one at a time.
    static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    fn reset(delay_ms: u64, fail: bool) {
        super::install_seam::INSTALLABLE.store(true, SeqCst);
        INSTALL_RUNNING.store(false, SeqCst);
        USER_DECLINED_INSTALL.store(false, SeqCst);
        *LAST_INSTALL_FAILURE.lock().unwrap() = None;
        *LAST_INSTALL_ERROR.lock().unwrap() = None;
        AVAILABLE.store(false, SeqCst);
        INSTALLS.store(0, SeqCst);
        DELAY_MS.store(delay_ms, SeqCst);
        FAIL.store(fail, SeqCst);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn no_install_where_there_is_no_renderer() {
        let _serial = SERIAL.lock().await;
        reset(0, false);
        super::install_seam::INSTALLABLE.store(false, SeqCst);
        assert!(!attempt_cef_install(true).await);
        assert!(!attempt_cef_install(false).await);
        assert_eq!(INSTALLS.load(SeqCst), 0);
        super::install_seam::INSTALLABLE.store(true, SeqCst);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_forced_requests_share_one_install() {
        let _serial = SERIAL.lock().await;
        reset(200, false);
        let tasks: Vec<_> = (0..4).map(|_| tokio::spawn(attempt_cef_install(true))).collect();
        for t in tasks {
            assert!(t.await.unwrap(), "every waiting request sees the installed renderer");
        }
        assert_eq!(INSTALLS.load(SeqCst), 1);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn auto_mode_does_not_wait_for_a_running_install() {
        let _serial = SERIAL.lock().await;
        reset(400, false);
        let starter = tokio::spawn(attempt_cef_install(true));
        tokio::time::sleep(Duration::from_millis(50)).await;
        let t = Instant::now();
        assert!(!attempt_cef_install(false).await);
        assert!(t.elapsed() < Duration::from_millis(100), "auto mode returned at once");
        assert!(starter.await.unwrap());
        assert_eq!(INSTALLS.load(SeqCst), 1);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn cancelling_the_initiator_keeps_the_install() {
        let _serial = SERIAL.lock().await;
        reset(300, false);
        let starter = tokio::spawn(attempt_cef_install(true));
        tokio::time::sleep(Duration::from_millis(50)).await;
        starter.abort();
        // A later request waits for the same install instead of starting one.
        assert!(attempt_cef_install(true).await);
        assert_eq!(INSTALLS.load(SeqCst), 1);
        assert!(!INSTALL_RUNNING.load(SeqCst));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_failure_backs_off_then_retries() {
        let _serial = SERIAL.lock().await;
        reset(0, true);
        assert!(!attempt_cef_install(true).await);
        assert_eq!(INSTALLS.load(SeqCst), 1);
        let err = LAST_INSTALL_ERROR.lock().unwrap().clone().unwrap_or_default();
        assert!(err.contains("simulated install failure"), "error kept for render=cef: {err}");
        // Within the backoff: no new attempt.
        assert!(!attempt_cef_install(true).await);
        assert_eq!(INSTALLS.load(SeqCst), 1);
        // After it: retried, and this time it works.
        FAIL.store(false, SeqCst);
        *LAST_INSTALL_FAILURE.lock().unwrap() =
            Some(Instant::now() - INSTALL_RETRY_AFTER - Duration::from_secs(1));
        assert!(attempt_cef_install(true).await);
        assert_eq!(INSTALLS.load(SeqCst), 2);
        assert!(LAST_INSTALL_ERROR.lock().unwrap().is_none());
    }
}
