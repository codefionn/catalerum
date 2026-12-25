//! Firecrawl scrape backend (SOUL §27).
//!
//! [Firecrawl](https://firecrawl.dev) renders JavaScript and returns clean
//! Markdown for a URL. It is the one non-open-source option here, but it is also
//! self-hostable, so this client points at either the cloud
//! (`https://api.firecrawl.dev`) or a private deployment via `base_url` — same
//! request shape, credentials referenced per workspace (SOUL §13).
//!
//! Speaks the **v2** API (`POST {base}/v2/scrape`). The cloud retired v1 (it
//! answers 410 since 2026-12-10); a self-hosted deployment needs a v2-capable
//! image. v2 differences this client relies on: formats are objects
//! (`{"type":"markdown"}`), `timeout` is milliseconds (1 000–300 000), `waitFor`
//! takes a CSS selector, `metadata.url` is the post-redirect URL while
//! `metadata.sourceURL` is the requested one, `metadata.title` may be an array,
//! and failures carry a machine-readable `code` beside `error`.
//!
//! Firecrawl already does HTML→Markdown server-side, so for a Markdown request we
//! pass its output straight through; for plain text we strip the Markdown locally
//! (`markdown.rs`).

use async_trait::async_trait;
use serde_json::{json, Value as Json};

use catalerum_core::error::{Error, Result};
use catalerum_core::provider::{FetchFormat, FetchRequest, FetchedPage, WebFetcher};

use crate::markdown;
use crate::policy::FetchPolicy;

/// Firecrawl cloud base URL.
pub const FIRECRAWL_CLOUD: &str = "https://api.firecrawl.dev";

/// The scrape endpoint path (v2 API).
const SCRAPE_PATH: &str = "/v2/scrape";

/// Firecrawl's accepted `timeout` range, in milliseconds.
const MIN_TIMEOUT_MS: u64 = 1_000;
const MAX_TIMEOUT_MS: u64 = 300_000;

/// Extra wall-clock time the HTTP call waits beyond the scrape `timeout` we ask
/// Firecrawl for, so its own 408 (with a useful body) arrives before our client
/// gives up.
const CLIENT_GRACE_SECS: u64 = 10;

/// A Firecrawl-backed [`WebFetcher`] (SOUL §27).
#[derive(Clone)]
pub struct FirecrawlFetcher {
    http: reqwest::Client,
    base_url: String,
    api_key: String,
    default_timeout_secs: u64,
    policy: FetchPolicy,
}

impl FirecrawlFetcher {
    /// Build a client. `base_url` defaults to the cloud when empty (a trailing
    /// `/v1` or `/v2` is tolerated and stripped); `api_key` is the Firecrawl key
    /// (or any value a self-hosted deployment accepts); `default_timeout_secs` is
    /// the scrape budget when a request sets none.
    pub fn new(
        base_url: Option<&str>,
        api_key: impl Into<String>,
        default_timeout_secs: u64,
        policy: FetchPolicy,
    ) -> Result<Self> {
        let base_url = base_url
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(FIRECRAWL_CLOUD)
            .trim_end_matches('/');
        // Accept a base URL copied with the API version on it.
        let base_url = base_url
            .strip_suffix("/v2")
            .or_else(|| base_url.strip_suffix("/v1"))
            .unwrap_or(base_url)
            .trim_end_matches('/')
            .to_string();
        let http = reqwest::Client::builder()
            .build()
            .map_err(|e| Error::provider(format!("building http client: {e}")))?;
        Ok(Self {
            http,
            base_url,
            api_key: api_key.into(),
            default_timeout_secs: default_timeout_secs.max(1),
            policy,
        })
    }

    /// The scrape endpoint URL.
    fn scrape_url(&self) -> String {
        format!("{}{SCRAPE_PATH}", self.base_url)
    }
}

/// Firecrawl's `timeout` (ms) for a scrape budget in seconds, clamped to the
/// range the API accepts.
fn scrape_timeout_ms(secs: u64) -> u64 {
    secs.saturating_mul(1_000)
        .clamp(MIN_TIMEOUT_MS, MAX_TIMEOUT_MS)
}

/// The v2 scrape request body for `request`.
fn scrape_body(request: &FetchRequest, timeout_ms: u64) -> Json {
    // `markdown` doubles as the source for a `Text` request.
    let format = if request.format == FetchFormat::Html {
        "html"
    } else {
        "markdown"
    };
    let mut body = json!({
        "url": request.url,
        "formats": [{ "type": format }],
        "onlyMainContent": request.main_content_only,
        "timeout": timeout_ms,
    });
    if let Some(sel) = request
        .wait_for
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        body["waitFor"] = Json::String(sel.to_string());
    }
    body
}

/// A readable error from a Firecrawl failure body (`{ success:false, error,
/// code? }`; a 429 carries only `error`). Falls back to the raw text.
fn failure_message(status: Option<reqwest::StatusCode>, text: &str) -> String {
    let parsed: Option<Json> = serde_json::from_str(text).ok();
    let error = parsed
        .as_ref()
        .and_then(|v| v.get("error"))
        .and_then(Json::as_str);
    let code = parsed
        .as_ref()
        .and_then(|v| v.get("code"))
        .and_then(Json::as_str);
    let detail = match (error, code) {
        (Some(e), Some(c)) => format!("{e} ({c})"),
        (Some(e), None) => e.to_string(),
        (None, Some(c)) => c.to_string(),
        (None, None) => text.trim().to_string(),
    };
    match status {
        Some(s) => format!("firecrawl returned {s}: {detail}"),
        None => format!("firecrawl: {detail}"),
    }
}

/// A metadata value that v2 may send as a string or an array of strings; the
/// first non-empty string wins.
fn first_str(v: Option<&Json>) -> Option<String> {
    match v? {
        Json::String(s) => Some(s.clone()),
        Json::Array(items) => items
            .iter()
            .filter_map(Json::as_str)
            .find(|s| !s.trim().is_empty())
            .map(str::to_string),
        _ => None,
    }
    .filter(|s| !s.trim().is_empty())
}

#[async_trait]
impl WebFetcher for FirecrawlFetcher {
    async fn fetch(&self, request: FetchRequest) -> Result<FetchedPage> {
        // Validate the target's scheme/host even though Firecrawl does the
        // fetching — keeps the egress posture consistent (SOUL §19) — and
        // re-check after DNS resolution so a public name that resolves to an
        // internal address is refused (matches the HTTP/browser backends).
        let url = self.policy.validate(&request.url)?;
        self.policy.guard_resolved(&url).await?;

        let secs = request.timeout_secs.unwrap_or(self.default_timeout_secs);
        let timeout_ms = scrape_timeout_ms(secs);
        let body = scrape_body(&request, timeout_ms);

        let resp = self
            .http
            .post(self.scrape_url())
            .bearer_auth(&self.api_key)
            .timeout(
                std::time::Duration::from_millis(timeout_ms)
                    + std::time::Duration::from_secs(CLIENT_GRACE_SECS),
            )
            .json(&body)
            .send()
            .await
            .map_err(|e| Error::provider(format!("firecrawl request failed: {e}")))?;

        if !resp.status().is_success() {
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            if status == reqwest::StatusCode::GONE {
                return Err(Error::provider(format!(
                    "{} — this Firecrawl deployment no longer serves {SCRAPE_PATH}; \
                     check fetch.firecrawl.base_url",
                    failure_message(Some(status), &text)
                )));
            }
            return Err(Error::provider(failure_message(Some(status), &text)));
        }

        let value: Json = resp
            .json()
            .await
            .map_err(|e| Error::provider(format!("decoding firecrawl response: {e}")))?;
        parse_scrape(&request, value, self.policy.max_bytes)
    }
}

/// Parse Firecrawl's v2 `{ success, data: { markdown, html, metadata, warning } }` body into
/// a [`FetchedPage`]. The returned content is capped at `max_bytes` so a large
/// (or hostile self-hosted) response can't blow the LLM's context (SOUL §27).
fn parse_scrape(request: &FetchRequest, value: Json, max_bytes: u64) -> Result<FetchedPage> {
    if value.get("success") == Some(&Json::Bool(false)) {
        let text = if value.get("error").is_some() || value.get("code").is_some() {
            value.to_string()
        } else {
            "unknown error".to_string()
        };
        return Err(Error::provider(failure_message(None, &text)));
    }
    let data = value
        .get("data")
        .ok_or_else(|| Error::provider("firecrawl response missing `data`"))?;

    if let Some(w) = data.get("warning").and_then(Json::as_str) {
        tracing::debug!(url = %request.url, warning = w, "firecrawl scrape warning");
    }

    let meta = data.get("metadata");
    let title = first_str(meta.and_then(|m| m.get("title")));
    let status = meta
        .and_then(|m| m.get("statusCode"))
        .and_then(Json::as_u64)
        .unwrap_or(200) as u16;
    // v2: `url` is the final URL after redirects, `sourceURL` the requested one.
    let final_url = meta
        .and_then(|m| m.get("url").or_else(|| m.get("sourceURL")))
        .and_then(Json::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(&request.url)
        .to_string();
    let content_type = first_str(meta.and_then(|m| m.get("contentType")));

    // Cap the received content at the policy byte budget (char-boundary safe) so
    // a large or hostile self-hosted response can't blow the LLM's context.
    let html = crate::policy::cap_str(
        data.get("html").and_then(Json::as_str).unwrap_or_default(),
        max_bytes,
    );
    let md = crate::policy::cap_str(
        data.get("markdown")
            .and_then(Json::as_str)
            .unwrap_or_default(),
        max_bytes,
    );

    // `raw_bytes` is the original HTML size when known; Firecrawl returns Markdown
    // directly, so for a Markdown/Text request it stays 0 (context ratio = None).
    let (content, raw_bytes) = match request.format {
        FetchFormat::Html => (html.to_string(), html.len() as u64),
        FetchFormat::Markdown => (md.to_string(), 0),
        FetchFormat::Text => (markdown::markdown_to_text(md), 0),
    };
    let content_bytes = content.len() as u64;

    Ok(FetchedPage {
        url: final_url,
        status,
        title,
        content_type,
        content,
        format: request.format,
        raw_bytes,
        content_bytes,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fc_response() -> Json {
        json!({
            "success": true,
            "data": {
                "markdown": "# Title\n\nBody text.",
                "metadata": {
                    "title": "Title",
                    "statusCode": 200,
                    "sourceURL": "https://example.com/a",
                    "url": "https://example.com/article"
                }
            }
        })
    }

    const CAP: u64 = 5 * 1024 * 1024;

    #[test]
    fn parses_markdown_scrape() {
        let req = FetchRequest::new("https://example.com/article");
        let page = parse_scrape(&req, fc_response(), CAP).unwrap();
        assert_eq!(page.content, "# Title\n\nBody text.");
        assert_eq!(page.title.as_deref(), Some("Title"));
        assert_eq!(page.status, 200);
        assert_eq!(page.url, "https://example.com/article");
        assert_eq!(page.format, FetchFormat::Markdown);
    }

    #[test]
    fn text_format_strips_markdown() {
        let req = FetchRequest::new("https://example.com/article").format(FetchFormat::Text);
        let page = parse_scrape(&req, fc_response(), CAP).unwrap();
        assert_eq!(page.content, "Title\nBody text.");
    }

    #[test]
    fn surfaces_firecrawl_failure() {
        let req = FetchRequest::new("https://example.com/");
        let v = json!({ "success": false, "error": "rate limited" });
        let err = parse_scrape(&req, v, CAP).unwrap_err();
        assert!(err.to_string().contains("rate limited"));
    }

    #[test]
    fn surfaces_v2_error_code() {
        let req = FetchRequest::new("https://example.com/");
        let v =
            json!({ "success": false, "error": "No cached data", "code": "SCRAPE_NO_CACHED_DATA" });
        let err = parse_scrape(&req, v, CAP).unwrap_err().to_string();
        assert!(err.contains("No cached data"), "{err}");
        assert!(err.contains("SCRAPE_NO_CACHED_DATA"), "{err}");
    }

    #[test]
    fn http_failure_message_reads_error_and_code() {
        let m = failure_message(
            Some(reqwest::StatusCode::PAYMENT_REQUIRED),
            r#"{"success":false,"error":"Insufficient credits","code":"insufficient_credits"}"#,
        );
        assert!(m.contains("402"), "{m}");
        assert!(
            m.contains("Insufficient credits (insufficient_credits)"),
            "{m}"
        );
        // 429 bodies carry only `error`; non-JSON bodies pass through.
        let m = failure_message(
            Some(reqwest::StatusCode::TOO_MANY_REQUESTS),
            r#"{"error":"slow down"}"#,
        );
        assert!(m.ends_with("slow down"), "{m}");
        let m = failure_message(Some(reqwest::StatusCode::BAD_GATEWAY), " upstream down \n");
        assert!(m.ends_with("upstream down"), "{m}");
    }

    #[test]
    fn prefers_final_url_and_falls_back_to_source_url() {
        let req = FetchRequest::new("https://example.com/req");
        let v = json!({ "success": true, "data": { "markdown": "x",
            "metadata": { "sourceURL": "https://example.com/req2" } } });
        assert_eq!(
            parse_scrape(&req, v, CAP).unwrap().url,
            "https://example.com/req2"
        );
        let v = json!({ "success": true, "data": { "markdown": "x" } });
        assert_eq!(
            parse_scrape(&req, v, CAP).unwrap().url,
            "https://example.com/req"
        );
    }

    #[test]
    fn array_title_takes_first_non_empty() {
        let req = FetchRequest::new("https://example.com/");
        let v = json!({ "success": true, "data": { "markdown": "x",
            "metadata": { "title": ["", "Real title", "Other"] } } });
        assert_eq!(
            parse_scrape(&req, v, CAP).unwrap().title.as_deref(),
            Some("Real title")
        );
    }

    #[test]
    fn body_uses_v2_object_formats_ms_timeout_and_wait_for() {
        let mut req = FetchRequest::new("https://example.com/");
        req.wait_for = Some("#content".into());
        let b = scrape_body(&req, 30_000);
        assert_eq!(b["formats"], json!([{ "type": "markdown" }]));
        assert_eq!(b["onlyMainContent"], json!(true));
        assert_eq!(b["timeout"], json!(30_000));
        assert_eq!(b["waitFor"], json!("#content"));

        let req = FetchRequest::new("https://example.com/").format(FetchFormat::Html);
        let b = scrape_body(&req, 1_000);
        assert_eq!(b["formats"], json!([{ "type": "html" }]));
        assert!(b.get("waitFor").is_none());

        let req = FetchRequest::new("https://example.com/").format(FetchFormat::Text);
        assert_eq!(
            scrape_body(&req, 1_000)["formats"],
            json!([{ "type": "markdown" }])
        );
    }

    #[test]
    fn timeout_is_clamped_to_the_api_range() {
        assert_eq!(scrape_timeout_ms(0), 1_000);
        assert_eq!(scrape_timeout_ms(30), 30_000);
        assert_eq!(scrape_timeout_ms(10_000), 300_000);
        assert_eq!(scrape_timeout_ms(u64::MAX), 300_000);
    }

    #[test]
    fn base_url_defaults_to_cloud_and_strips_version_suffix() {
        let p = FetchPolicy::default();
        let f = FirecrawlFetcher::new(None, "k", 30, p.clone()).unwrap();
        assert_eq!(f.scrape_url(), "https://api.firecrawl.dev/v2/scrape");
        let f = FirecrawlFetcher::new(Some("  "), "k", 30, p.clone()).unwrap();
        assert_eq!(f.scrape_url(), "https://api.firecrawl.dev/v2/scrape");
        for base in [
            "http://fc.internal:3002",
            "http://fc.internal:3002/",
            "http://fc.internal:3002/v1",
            "http://fc.internal:3002/v2/",
        ] {
            let f = FirecrawlFetcher::new(Some(base), "k", 30, p.clone()).unwrap();
            assert_eq!(
                f.scrape_url(),
                "http://fc.internal:3002/v2/scrape",
                "{base}"
            );
        }
    }

    #[test]
    fn content_is_capped_at_max_bytes() {
        let big = "x".repeat(10_000);
        let v = json!({ "success": true, "data": { "markdown": big } });
        let req = FetchRequest::new("https://example.com/");
        let page = parse_scrape(&req, v, 100).unwrap();
        assert_eq!(page.content.len(), 100);
    }
}
