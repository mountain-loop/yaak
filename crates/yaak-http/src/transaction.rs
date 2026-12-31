use crate::cookies::CookieStore;
use crate::error::Result;
use crate::sender::{HttpResponse, HttpResponseEvent, HttpSender, RedirectBehavior};
use crate::types::{SendableBody, SendableHttpRequest};
use log::debug;
use tokio::sync::mpsc;
use tokio::sync::watch::Receiver;
use url::Url;

/// HTTP Transaction that manages the lifecycle of a request, including redirect handling
pub struct HttpTransaction<S: HttpSender> {
    sender: S,
    max_redirects: usize,
    cookie_store: Option<CookieStore>,
    send_cookies: bool,
    store_cookies: bool,
}

impl<S: HttpSender> HttpTransaction<S> {
    /// Create a new transaction with default settings
    pub fn new(sender: S) -> Self {
        Self {
            sender,
            max_redirects: 10,
            cookie_store: None,
            send_cookies: false,
            store_cookies: false,
        }
    }

    /// Create a new transaction with custom max redirects
    pub fn with_max_redirects(sender: S, max_redirects: usize) -> Self {
        Self {
            sender,
            max_redirects,
            cookie_store: None,
            send_cookies: false,
            store_cookies: false,
        }
    }

    /// Create a new transaction with a cookie store
    pub fn with_cookie_store(sender: S, cookie_store: CookieStore) -> Self {
        Self {
            sender,
            max_redirects: 10,
            cookie_store: Some(cookie_store),
            send_cookies: true,
            store_cookies: true,
        }
    }

    /// Create a new transaction with a cookie store and explicit send/store behavior
    pub fn with_cookie_behavior(
        sender: S,
        cookie_store: CookieStore,
        send_cookies: bool,
        store_cookies: bool,
    ) -> Self {
        Self {
            sender,
            max_redirects: 10,
            cookie_store: Some(cookie_store),
            send_cookies,
            store_cookies,
        }
    }

    /// Create a new transaction with custom max redirects and a cookie store
    pub fn with_options(
        sender: S,
        max_redirects: usize,
        cookie_store: Option<CookieStore>,
    ) -> Self {
        Self {
            sender,
            max_redirects,
            send_cookies: cookie_store.is_some(),
            store_cookies: cookie_store.is_some(),
            cookie_store,
        }
    }

    /// Execute the request with cancellation support.
    /// Returns an HttpResponse with unconsumed body - caller decides how to consume it.
    /// Events are sent through the provided channel.
    pub async fn execute_with_cancellation(
        &self,
        request: SendableHttpRequest,
        mut cancelled_rx: Receiver<bool>,
        event_tx: mpsc::Sender<HttpResponseEvent>,
    ) -> Result<HttpResponse> {
        let mut redirect_count = 0;
        let mut current_url = request.url;
        let mut current_method = request.method;
        let mut current_headers = request.headers;
        let mut current_body = request.body;

        // Helper to send events (ignores errors if receiver is dropped or channel is full)
        let send_event = |event: HttpResponseEvent| {
            let _ = event_tx.try_send(event);
        };

        loop {
            // Check for cancellation before each request
            if *cancelled_rx.borrow() {
                return Err(crate::error::Error::RequestCanceledError);
            }

            // Inject cookies into headers if we have a cookie store
            let headers_with_cookies = if self.send_cookies {
                let mut headers = current_headers.clone();
                if let (Some(cookie_store), Ok(url)) =
                    (&self.cookie_store, Url::parse(&current_url))
                {
                    if let Some(cookie_header) = cookie_store.get_cookie_header(&url) {
                        debug!("Injecting Cookie header: {}", cookie_header);
                        // Check if there's already a Cookie header and merge if so
                        if let Some(existing) =
                            headers.iter_mut().find(|h| h.0.eq_ignore_ascii_case("cookie"))
                        {
                            existing.1 = format!("{}; {}", existing.1, cookie_header);
                        } else {
                            headers.push(("Cookie".to_string(), cookie_header));
                        }
                    }
                }
                headers
            } else {
                current_headers.clone()
            };

            // Build request for this iteration
            let preserved_body = match &current_body {
                Some(SendableBody::Bytes(b)) => Some(SendableBody::Bytes(b.clone())),
                _ => None,
            };
            let request_had_body = current_body.is_some();
            let req = SendableHttpRequest {
                url: current_url.clone(),
                method: current_method.clone(),
                headers: headers_with_cookies,
                body: current_body,
                options: request.options.clone(),
            };

            // Execute with cancellation support
            let response = tokio::select! {
                result = self.sender.send(req, event_tx.clone()) => result?,
                _ = cancelled_rx.changed() => {
                    return Err(crate::error::Error::RequestCanceledError);
                }
            };

            // Parse Set-Cookie headers and store cookies
            if self.store_cookies {
                if let (Some(cookie_store), Ok(url)) =
                    (&self.cookie_store, Url::parse(&current_url))
                {
                    let set_cookie_headers: Vec<String> = response
                        .headers
                        .iter()
                        .filter(|(k, _)| k.eq_ignore_ascii_case("set-cookie"))
                        .map(|(_, v)| v.clone())
                        .collect();

                    if !set_cookie_headers.is_empty() {
                        debug!("Storing {} cookies from response", set_cookie_headers.len());
                        cookie_store.store_cookies_from_response(&url, &set_cookie_headers);
                    }
                }
            }

            if !Self::is_redirect(response.status) {
                // Not a redirect - return the response for caller to consume body
                return Ok(response);
            }

            if !request.options.follow_redirects {
                // Redirects disabled - return the redirect response as-is
                return Ok(response);
            }

            // Without somewhere to go next, the redirect itself is the final response. Failing here
            // would hide its headers and body, which are all the server had to say.
            let next_url = match Self::redirect_target(&current_url, &response.headers) {
                Ok(url) => url,
                Err(reason) => {
                    send_event(HttpResponseEvent::Info(format!("Not redirecting: {reason}")));
                    return Ok(response);
                }
            };

            // Check if we've exceeded max redirects
            if redirect_count >= self.max_redirects {
                // Drain the response before returning error
                let _ = response.drain().await;
                return Err(crate::error::Error::RequestError(format!(
                    "Maximum redirect limit ({}) exceeded",
                    self.max_redirects
                )));
            }

            // Get status before draining
            let status = response.status;

            send_event(HttpResponseEvent::Info("Ignoring the response body".to_string()));

            // Drain the redirect response body before following
            response.drain().await?;

            // Update the request URL
            let previous_url = std::mem::replace(&mut current_url, next_url);

            // Determine redirect behavior based on status code and method
            let behavior = if status == 303 {
                // 303 See Other always changes to GET
                RedirectBehavior::DropBody
            } else if (status == 301 || status == 302) && current_method == "POST" {
                // For 301/302, change POST to GET (common browser behavior)
                RedirectBehavior::DropBody
            } else {
                // For 307 and 308, the method and body are preserved
                // Also for 301/302 with non-POST methods
                RedirectBehavior::Preserve
            };

            let mut dropped_headers =
                Self::remove_sensitive_headers(&mut current_headers, &previous_url, &current_url);

            // Handle method changes for certain redirect codes
            if matches!(behavior, RedirectBehavior::DropBody) {
                if current_method != "GET" {
                    current_method = "GET".to_string();
                }
                // Remove content-related headers
                current_headers.retain(|h| {
                    let name_lower = h.0.to_lowercase();
                    let should_drop =
                        name_lower.starts_with("content-") || name_lower == "transfer-encoding";
                    if should_drop {
                        Self::push_header_if_missing(&mut dropped_headers, &h.0);
                    }
                    !should_drop
                });
            }

            // Restore body for Preserve redirects (307/308), drop for others.
            // Stream bodies can't be replayed (same limitation as reqwest).
            current_body = if matches!(behavior, RedirectBehavior::Preserve) {
                if request_had_body && preserved_body.is_none() {
                    // Stream body was consumed and can't be replayed (same as reqwest)
                    return Err(crate::error::Error::RequestError(
                        "Cannot follow redirect: request body was a stream and cannot be resent"
                            .to_string(),
                    ));
                }
                preserved_body
            } else {
                None
            };

            // Body was dropped if the request had one but we can't resend it
            let dropped_body = request_had_body && current_body.is_none();

            send_event(HttpResponseEvent::Redirect {
                url: current_url.clone(),
                status,
                behavior: behavior.clone(),
                dropped_body,
                dropped_headers,
            });

            redirect_count += 1;
        }
    }

    /// Resolve the URL a redirect response points at, or the reason it can't be followed: S3
    /// answers a request for a bucket in another region with a 301 that has no Location, and OAuth
    /// servers redirect native apps to their own scheme (`myapp://callback?code=...`).
    fn redirect_target(
        current_url: &str,
        headers: &[(String, String)],
    ) -> std::result::Result<String, String> {
        // HTTP headers are case-insensitive, so we need to search for any casing
        let (_, location) = headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("location"))
            .ok_or("the response has no Location header")?;

        let url = Url::parse(current_url)
            .and_then(|url| url.join(location))
            .map_err(|e| format!("the Location header is invalid: {e}"))?;

        match url.scheme() {
            "http" | "https" => Ok(url.to_string()),
            scheme if url.has_authority() => Err(format!("{scheme}:// is not an HTTP URL")),
            scheme => Err(format!("{scheme}: is not an HTTP URL")),
        }
    }

    /// Remove sensitive headers when redirecting to a different host.
    /// This matches reqwest's `remove_sensitive_headers()` behavior and prevents
    /// credentials from being forwarded to third-party servers (e.g., an
    /// Authorization header sent from an API redirect to an S3 bucket).
    fn remove_sensitive_headers(
        headers: &mut Vec<(String, String)>,
        previous_url: &str,
        next_url: &str,
    ) -> Vec<String> {
        let mut dropped_headers = Vec::new();
        let previous_host = Url::parse(previous_url).ok().and_then(|u| {
            u.host_str().map(|h| format!("{}:{}", h, u.port_or_known_default().unwrap_or(0)))
        });
        let next_host = Url::parse(next_url).ok().and_then(|u| {
            u.host_str().map(|h| format!("{}:{}", h, u.port_or_known_default().unwrap_or(0)))
        });
        if previous_host != next_host {
            headers.retain(|h| {
                let name_lower = h.0.to_lowercase();
                let should_drop = name_lower == "authorization"
                    || name_lower == "cookie"
                    || name_lower == "cookie2"
                    || name_lower == "proxy-authorization"
                    || name_lower == "www-authenticate";
                if should_drop {
                    Self::push_header_if_missing(&mut dropped_headers, &h.0);
                }
                !should_drop
            });
        }
        dropped_headers
    }

    fn push_header_if_missing(headers: &mut Vec<String>, name: &str) {
        if !headers.iter().any(|h| h.eq_ignore_ascii_case(name)) {
            headers.push(name.to_string());
        }
    }

    /// Check if a status code indicates a redirect
    fn is_redirect(status: u16) -> bool {
        matches!(status, 301 | 302 | 303 | 307 | 308)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::decompress::ContentEncoding;
    use crate::sender::{HttpResponseEvent, HttpSender};
    use async_trait::async_trait;
    use std::pin::Pin;
    use std::sync::Arc;
    use tokio::io::AsyncRead;
    use tokio::sync::Mutex;

    /// Captured request metadata for test assertions
    #[derive(Debug, Clone)]
    #[allow(dead_code)]
    struct CapturedRequest {
        url: String,
        method: String,
        headers: Vec<(String, String)>,
    }

    /// Mock sender for testing
    struct MockSender {
        responses: Arc<Mutex<Vec<MockResponse>>>,
        /// Captured requests for assertions
        captured_requests: Arc<Mutex<Vec<CapturedRequest>>>,
    }

    struct MockResponse {
        status: u16,
        headers: Vec<(String, String)>,
        body: Vec<u8>,
    }

    impl MockSender {
        fn new(responses: Vec<MockResponse>) -> Self {
            Self {
                responses: Arc::new(Mutex::new(responses)),
                captured_requests: Arc::new(Mutex::new(Vec::new())),
            }
        }
    }

    #[async_trait]
    impl HttpSender for MockSender {
        async fn send(
            &self,
            request: SendableHttpRequest,
            _event_tx: mpsc::Sender<HttpResponseEvent>,
        ) -> Result<HttpResponse> {
            // Capture the request metadata for later assertions
            self.captured_requests.lock().await.push(CapturedRequest {
                url: request.url.clone(),
                method: request.method.clone(),
                headers: request.headers.clone(),
            });

            let mut responses = self.responses.lock().await;
            if responses.is_empty() {
                Err(crate::error::Error::RequestError("No more mock responses".to_string()))
            } else {
                let mock = responses.remove(0);
                // Create a simple in-memory stream from the body
                let body_stream: Pin<Box<dyn AsyncRead + Send>> =
                    Box::pin(std::io::Cursor::new(mock.body));
                Ok(HttpResponse::new(
                    mock.status,
                    None, // status_reason
                    mock.headers,
                    Vec::new(),
                    None,                              // content_length
                    "https://example.com".to_string(), // url
                    None,                              // remote_addr
                    Some("HTTP/1.1".to_string()),      // version
                    body_stream,
                    ContentEncoding::Identity,
                ))
            }
        }
    }

    #[tokio::test]
    async fn test_transaction_no_redirect() {
        let response = MockResponse { status: 200, headers: Vec::new(), body: b"OK".to_vec() };
        let sender = MockSender::new(vec![response]);
        let transaction = HttpTransaction::new(sender);

        let request = SendableHttpRequest {
            url: "https://example.com".to_string(),
            method: "GET".to_string(),
            headers: vec![],
            ..Default::default()
        };

        let (_tx, rx) = tokio::sync::watch::channel(false);
        let (event_tx, _event_rx) = mpsc::channel(100);
        let result = transaction.execute_with_cancellation(request, rx, event_tx).await.unwrap();
        assert_eq!(result.status, 200);

        // Consume the body to verify it
        let (body, _) = result.bytes().await.unwrap();
        assert_eq!(body, b"OK");
    }

    #[tokio::test]
    async fn test_transaction_single_redirect() {
        let redirect_headers =
            vec![("Location".to_string(), "https://example.com/new".to_string())];

        let responses = vec![
            MockResponse { status: 302, headers: redirect_headers, body: vec![] },
            MockResponse { status: 200, headers: Vec::new(), body: b"Final".to_vec() },
        ];

        let sender = MockSender::new(responses);
        let transaction = HttpTransaction::new(sender);

        let request = SendableHttpRequest {
            url: "https://example.com/old".to_string(),
            method: "GET".to_string(),
            options: crate::types::SendableHttpRequestOptions {
                follow_redirects: true,
                ..Default::default()
            },
            ..Default::default()
        };

        let (_tx, rx) = tokio::sync::watch::channel(false);
        let (event_tx, _event_rx) = mpsc::channel(100);
        let result = transaction.execute_with_cancellation(request, rx, event_tx).await.unwrap();
        assert_eq!(result.status, 200);

        let (body, _) = result.bytes().await.unwrap();
        assert_eq!(body, b"Final");
    }

    #[tokio::test]
    async fn test_transaction_relative_redirect_urls() {
        for (initial, location, expected) in [
            ("https://api.example/a/resource", "//cdn.example/file", "https://cdn.example/file"),
            ("https://api.example/a/resource", "?page=2", "https://api.example/a/resource?page=2"),
            ("https://api.example", "next", "https://api.example/next"),
            ("https://api.example/a/resource", "../next", "https://api.example/next"),
            (
                "https://api.example/a/resource?page=1",
                "#section",
                "https://api.example/a/resource?page=1#section",
            ),
            ("https://api.example/a/resource", "/next", "https://api.example/next"),
            (
                "https://api.example/a/resource",
                "https://other.example/next",
                "https://other.example/next",
            ),
        ] {
            let sender = MockSender::new(vec![
                MockResponse {
                    status: 302,
                    headers: vec![("Location".to_string(), location.to_string())],
                    body: vec![],
                },
                MockResponse { status: 200, headers: vec![], body: vec![] },
            ]);
            let captured = sender.captured_requests.clone();
            let transaction = HttpTransaction::new(sender);
            let request = SendableHttpRequest {
                url: initial.to_string(),
                method: "GET".to_string(),
                options: crate::types::SendableHttpRequestOptions {
                    follow_redirects: true,
                    ..Default::default()
                },
                ..Default::default()
            };
            let (_tx, rx) = tokio::sync::watch::channel(false);
            let (event_tx, _event_rx) = mpsc::channel(100);
            let result =
                transaction.execute_with_cancellation(request, rx, event_tx).await.unwrap();
            assert_eq!(result.status, 200);
            let requests = captured.lock().await;
            assert_eq!(requests.len(), 2);
            assert_eq!(requests[1].url, expected, "Location: {location}, base: {initial}");
        }
    }

    #[tokio::test]
    async fn test_redirect_that_cannot_be_followed_is_the_response() {
        for (status, location, reason) in [
            (301, None, "Not redirecting: the response has no Location header"),
            (307, None, "Not redirecting: the response has no Location header"),
            (
                302,
                Some("myapp://callback?code=abc"),
                "Not redirecting: myapp:// is not an HTTP URL",
            ),
            (302, Some("mailto:help@example.com"), "Not redirecting: mailto: is not an HTTP URL"),
            (
                302,
                Some("http://[bad"),
                "Not redirecting: the Location header is invalid: invalid IPv6 address",
            ),
        ] {
            let mut headers = vec![("Set-Cookie".to_string(), "seen=1".to_string())];
            headers.extend(location.map(|l| ("location".to_string(), l.to_string())));
            let sender = MockSender::new(vec![MockResponse {
                status,
                headers: headers.clone(),
                body: b"<Code>PermanentRedirect</Code>".to_vec(),
            }]);
            let captured = sender.captured_requests.clone();
            let cookie_store = CookieStore::new();
            let transaction = HttpTransaction::with_cookie_store(sender, cookie_store.clone());
            let request = SendableHttpRequest {
                url: "https://example.com/start".to_string(),
                method: "GET".to_string(),
                options: crate::types::SendableHttpRequestOptions {
                    follow_redirects: true,
                    ..Default::default()
                },
                ..Default::default()
            };

            let (_tx, rx) = tokio::sync::watch::channel(false);
            let (event_tx, mut event_rx) = mpsc::channel(100);
            let result = transaction
                .execute_with_cancellation(request, rx, event_tx)
                .await
                .unwrap_or_else(|e| panic!("{status} to {location:?} failed: {e}"));

            assert_eq!(result.status, status);
            assert_eq!(result.headers, headers);
            let (body, _) = result.bytes().await.unwrap();
            assert_eq!(body, b"<Code>PermanentRedirect</Code>");
            assert_eq!(captured.lock().await.len(), 1);
            assert_eq!(cookie_store.get_all_cookies().len(), 1);

            let mut events = Vec::new();
            while let Ok(event) = event_rx.try_recv() {
                events.push(event);
            }
            assert!(
                matches!(events.as_slice(), [HttpResponseEvent::Info(message)] if message == reason),
                "{status} to {location:?}: {events:?}"
            );
        }
    }

    #[tokio::test]
    async fn test_redirect_that_cannot_be_followed_after_other_redirects() {
        // The last hop allowed by the limit isn't another redirect to follow, so it isn't an error
        let sender = MockSender::new(vec![
            MockResponse {
                status: 302,
                headers: vec![("Location".to_string(), "/authorize".to_string())],
                body: vec![],
            },
            MockResponse {
                status: 302,
                headers: vec![("Location".to_string(), "myapp://callback?code=abc".to_string())],
                body: vec![],
            },
        ]);
        let captured = sender.captured_requests.clone();
        let transaction = HttpTransaction::with_max_redirects(sender, 1);
        let request = SendableHttpRequest {
            url: "https://example.com/login".to_string(),
            method: "GET".to_string(),
            options: crate::types::SendableHttpRequestOptions {
                follow_redirects: true,
                ..Default::default()
            },
            ..Default::default()
        };

        let (_tx, rx) = tokio::sync::watch::channel(false);
        let (event_tx, _event_rx) = mpsc::channel(100);
        let result = transaction.execute_with_cancellation(request, rx, event_tx).await.unwrap();

        assert_eq!(result.status, 302);
        assert_eq!(
            result.headers,
            vec![("Location".to_string(), "myapp://callback?code=abc".to_string())]
        );
        let requests = captured.lock().await;
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[1].url, "https://example.com/authorize");
    }

    #[tokio::test]
    async fn test_transaction_max_redirects_exceeded() {
        let redirect_headers =
            vec![("Location".to_string(), "https://example.com/loop".to_string())];

        // Create more redirects than allowed
        let responses: Vec<MockResponse> = (0..12)
            .map(|_| MockResponse { status: 302, headers: redirect_headers.clone(), body: vec![] })
            .collect();

        let sender = MockSender::new(responses);
        let transaction = HttpTransaction::with_max_redirects(sender, 10);

        let request = SendableHttpRequest {
            url: "https://example.com/start".to_string(),
            method: "GET".to_string(),
            options: crate::types::SendableHttpRequestOptions {
                follow_redirects: true,
                ..Default::default()
            },
            ..Default::default()
        };

        let (_tx, rx) = tokio::sync::watch::channel(false);
        let (event_tx, _event_rx) = mpsc::channel(100);
        let result = transaction.execute_with_cancellation(request, rx, event_tx).await;
        if let Err(crate::error::Error::RequestError(msg)) = result {
            assert!(msg.contains("Maximum redirect limit"));
        } else {
            panic!("Expected RequestError with max redirect message. Got {result:?}");
        }
    }

    #[test]
    fn test_is_redirect() {
        assert!(HttpTransaction::<MockSender>::is_redirect(301));
        assert!(HttpTransaction::<MockSender>::is_redirect(302));
        assert!(HttpTransaction::<MockSender>::is_redirect(303));
        assert!(HttpTransaction::<MockSender>::is_redirect(307));
        assert!(HttpTransaction::<MockSender>::is_redirect(308));
        assert!(!HttpTransaction::<MockSender>::is_redirect(200));
        assert!(!HttpTransaction::<MockSender>::is_redirect(404));
        assert!(!HttpTransaction::<MockSender>::is_redirect(500));
    }

    #[tokio::test]
    async fn test_cookie_injection() {
        // Create a mock sender that verifies the Cookie header was injected
        struct CookieVerifyingSender {
            expected_cookie: String,
        }

        #[async_trait]
        impl HttpSender for CookieVerifyingSender {
            async fn send(
                &self,
                request: SendableHttpRequest,
                _event_tx: mpsc::Sender<HttpResponseEvent>,
            ) -> Result<HttpResponse> {
                // Verify the Cookie header was injected
                let cookie_header =
                    request.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case("cookie"));

                assert!(cookie_header.is_some(), "Cookie header should be present");
                assert!(
                    cookie_header.unwrap().1.contains(&self.expected_cookie),
                    "Cookie header should contain expected value"
                );

                let body_stream: Pin<Box<dyn AsyncRead + Send>> =
                    Box::pin(std::io::Cursor::new(vec![]));
                Ok(HttpResponse::new(
                    200,
                    None,
                    Vec::new(),
                    Vec::new(),
                    None,
                    "https://example.com".to_string(),
                    None,
                    Some("HTTP/1.1".to_string()),
                    body_stream,
                    ContentEncoding::Identity,
                ))
            }
        }

        use yaak_models::models::{Cookie, CookieDomain, CookieExpires};

        // Create a cookie store with a test cookie
        let cookie = Cookie {
            name: "session".to_string(),
            value: "abc123".to_string(),
            domain: CookieDomain::HostOnly("example.com".to_string()),
            expires: CookieExpires::SessionEnd,
            path: "/".to_string(),
            secure: false,
            http_only: false,
            same_site: None,
        };
        let cookie_store = CookieStore::from_cookies(vec![cookie]);

        let sender = CookieVerifyingSender { expected_cookie: "session=abc123".to_string() };
        let transaction = HttpTransaction::with_cookie_store(sender, cookie_store);

        let request = SendableHttpRequest {
            url: "https://example.com/api".to_string(),
            method: "GET".to_string(),
            headers: vec![],
            ..Default::default()
        };

        let (_tx, rx) = tokio::sync::watch::channel(false);
        let (event_tx, _event_rx) = mpsc::channel(100);
        let result = transaction.execute_with_cancellation(request, rx, event_tx).await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_cookie_injection_can_be_disabled() {
        struct CookieRejectingSender;

        #[async_trait]
        impl HttpSender for CookieRejectingSender {
            async fn send(
                &self,
                request: SendableHttpRequest,
                _event_tx: mpsc::Sender<HttpResponseEvent>,
            ) -> Result<HttpResponse> {
                let cookie_header =
                    request.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case("cookie"));
                assert!(cookie_header.is_none(), "Cookie header should not be present");

                let body_stream: Pin<Box<dyn AsyncRead + Send>> =
                    Box::pin(std::io::Cursor::new(vec![]));
                Ok(HttpResponse::new(
                    200,
                    None,
                    Vec::new(),
                    Vec::new(),
                    None,
                    "https://example.com".to_string(),
                    None,
                    Some("HTTP/1.1".to_string()),
                    body_stream,
                    ContentEncoding::Identity,
                ))
            }
        }

        use yaak_models::models::{Cookie, CookieDomain, CookieExpires};

        let cookie = Cookie {
            name: "session".to_string(),
            value: "abc123".to_string(),
            domain: CookieDomain::HostOnly("example.com".to_string()),
            expires: CookieExpires::SessionEnd,
            path: "/".to_string(),
            secure: false,
            http_only: false,
            same_site: None,
        };
        let cookie_store = CookieStore::from_cookies(vec![cookie]);
        let transaction =
            HttpTransaction::with_cookie_behavior(CookieRejectingSender, cookie_store, false, true);

        let request = SendableHttpRequest {
            url: "https://example.com/api".to_string(),
            method: "GET".to_string(),
            headers: vec![],
            ..Default::default()
        };

        let (_tx, rx) = tokio::sync::watch::channel(false);
        let (event_tx, _event_rx) = mpsc::channel(100);
        let result = transaction.execute_with_cancellation(request, rx, event_tx).await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_set_cookie_parsing() {
        // Create a cookie store
        let cookie_store = CookieStore::new();

        // Mock sender that returns a Set-Cookie header
        struct SetCookieSender;

        #[async_trait]
        impl HttpSender for SetCookieSender {
            async fn send(
                &self,
                _request: SendableHttpRequest,
                _event_tx: mpsc::Sender<HttpResponseEvent>,
            ) -> Result<HttpResponse> {
                let headers =
                    vec![("set-cookie".to_string(), "session=xyz789; Path=/".to_string())];

                let body_stream: Pin<Box<dyn AsyncRead + Send>> =
                    Box::pin(std::io::Cursor::new(vec![]));
                Ok(HttpResponse::new(
                    200,
                    None,
                    headers,
                    Vec::new(),
                    None,
                    "https://example.com".to_string(),
                    None,
                    Some("HTTP/1.1".to_string()),
                    body_stream,
                    ContentEncoding::Identity,
                ))
            }
        }

        let sender = SetCookieSender;
        let transaction = HttpTransaction::with_cookie_store(sender, cookie_store.clone());

        let request = SendableHttpRequest {
            url: "https://example.com/login".to_string(),
            method: "POST".to_string(),
            headers: vec![],
            ..Default::default()
        };

        let (_tx, rx) = tokio::sync::watch::channel(false);
        let (event_tx, _event_rx) = mpsc::channel(100);
        let result = transaction.execute_with_cancellation(request, rx, event_tx).await;
        assert!(result.is_ok());

        // Verify the cookie was stored
        let cookies = cookie_store.get_all_cookies();
        assert_eq!(cookies.len(), 1);
        assert_eq!(cookies[0].name, "session");
        assert_eq!(cookies[0].value, "xyz789");
    }

    #[tokio::test]
    async fn test_set_cookie_storage_can_be_disabled() {
        let cookie_store = CookieStore::new();

        struct SetCookieSender;

        #[async_trait]
        impl HttpSender for SetCookieSender {
            async fn send(
                &self,
                _request: SendableHttpRequest,
                _event_tx: mpsc::Sender<HttpResponseEvent>,
            ) -> Result<HttpResponse> {
                let headers =
                    vec![("set-cookie".to_string(), "session=xyz789; Path=/".to_string())];

                let body_stream: Pin<Box<dyn AsyncRead + Send>> =
                    Box::pin(std::io::Cursor::new(vec![]));
                Ok(HttpResponse::new(
                    200,
                    None,
                    headers,
                    Vec::new(),
                    None,
                    "https://example.com".to_string(),
                    None,
                    Some("HTTP/1.1".to_string()),
                    body_stream,
                    ContentEncoding::Identity,
                ))
            }
        }

        let transaction = HttpTransaction::with_cookie_behavior(
            SetCookieSender,
            cookie_store.clone(),
            true,
            false,
        );

        let request = SendableHttpRequest {
            url: "https://example.com/login".to_string(),
            method: "POST".to_string(),
            headers: vec![],
            ..Default::default()
        };

        let (_tx, rx) = tokio::sync::watch::channel(false);
        let (event_tx, _event_rx) = mpsc::channel(100);
        let result = transaction.execute_with_cancellation(request, rx, event_tx).await;
        assert!(result.is_ok());
        assert!(cookie_store.get_all_cookies().is_empty());
    }

    #[tokio::test]
    async fn test_multiple_set_cookie_headers() {
        // Create a cookie store
        let cookie_store = CookieStore::new();

        // Mock sender that returns multiple Set-Cookie headers
        struct MultiSetCookieSender;

        #[async_trait]
        impl HttpSender for MultiSetCookieSender {
            async fn send(
                &self,
                _request: SendableHttpRequest,
                _event_tx: mpsc::Sender<HttpResponseEvent>,
            ) -> Result<HttpResponse> {
                // Multiple Set-Cookie headers (this is standard HTTP behavior)
                let headers = vec![
                    ("set-cookie".to_string(), "session=abc123; Path=/".to_string()),
                    ("set-cookie".to_string(), "user_id=42; Path=/".to_string()),
                    (
                        "set-cookie".to_string(),
                        "preferences=dark; Path=/; Max-Age=86400".to_string(),
                    ),
                ];

                let body_stream: Pin<Box<dyn AsyncRead + Send>> =
                    Box::pin(std::io::Cursor::new(vec![]));
                Ok(HttpResponse::new(
                    200,
                    None,
                    headers,
                    Vec::new(),
                    None,
                    "https://example.com".to_string(),
                    None,
                    Some("HTTP/1.1".to_string()),
                    body_stream,
                    ContentEncoding::Identity,
                ))
            }
        }

        let sender = MultiSetCookieSender;
        let transaction = HttpTransaction::with_cookie_store(sender, cookie_store.clone());

        let request = SendableHttpRequest {
            url: "https://example.com/login".to_string(),
            method: "POST".to_string(),
            headers: vec![],
            ..Default::default()
        };

        let (_tx, rx) = tokio::sync::watch::channel(false);
        let (event_tx, _event_rx) = mpsc::channel(100);
        let result = transaction.execute_with_cancellation(request, rx, event_tx).await;
        assert!(result.is_ok());

        // Verify all three cookies were stored
        let cookies = cookie_store.get_all_cookies();
        assert_eq!(cookies.len(), 3, "All three Set-Cookie headers should be parsed and stored");

        let cookie_values: Vec<_> =
            cookies.iter().map(|c| format!("{}={}", c.name, c.value)).collect();
        assert!(
            cookie_values.iter().any(|c| c == "session=abc123"),
            "session cookie should be stored"
        );
        assert!(cookie_values.iter().any(|c| c == "user_id=42"), "user_id cookie should be stored");
        assert!(
            cookie_values.iter().any(|c| c == "preferences=dark"),
            "preferences cookie should be stored"
        );
    }

    #[tokio::test]
    async fn test_cookies_across_redirects() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        // Create a cookie store
        let cookie_store = CookieStore::new();

        // Track request count
        let request_count = Arc::new(AtomicUsize::new(0));
        let request_count_clone = request_count.clone();

        struct RedirectWithCookiesSender {
            request_count: Arc<AtomicUsize>,
        }

        #[async_trait]
        impl HttpSender for RedirectWithCookiesSender {
            async fn send(
                &self,
                request: SendableHttpRequest,
                _event_tx: mpsc::Sender<HttpResponseEvent>,
            ) -> Result<HttpResponse> {
                let count = self.request_count.fetch_add(1, Ordering::SeqCst);

                let (status, headers) = if count == 0 {
                    // First request: return redirect with Set-Cookie
                    let h = vec![
                        ("location".to_string(), "https://example.com/final".to_string()),
                        ("set-cookie".to_string(), "redirect_cookie=value1".to_string()),
                    ];
                    (302, h)
                } else {
                    // Second request: verify cookie was sent
                    let cookie_header =
                        request.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case("cookie"));

                    assert!(cookie_header.is_some(), "Cookie header should be present on redirect");
                    assert!(
                        cookie_header.unwrap().1.contains("redirect_cookie=value1"),
                        "Redirect cookie should be included"
                    );

                    (200, Vec::new())
                };

                let body_stream: Pin<Box<dyn AsyncRead + Send>> =
                    Box::pin(std::io::Cursor::new(vec![]));
                Ok(HttpResponse::new(
                    status,
                    None,
                    headers,
                    Vec::new(),
                    None,
                    "https://example.com".to_string(),
                    None,
                    Some("HTTP/1.1".to_string()),
                    body_stream,
                    ContentEncoding::Identity,
                ))
            }
        }

        let sender = RedirectWithCookiesSender { request_count: request_count_clone };
        let transaction = HttpTransaction::with_cookie_store(sender, cookie_store);

        let request = SendableHttpRequest {
            url: "https://example.com/start".to_string(),
            method: "GET".to_string(),
            headers: vec![],
            options: crate::types::SendableHttpRequestOptions {
                follow_redirects: true,
                ..Default::default()
            },
            ..Default::default()
        };

        let (_tx, rx) = tokio::sync::watch::channel(false);
        let (event_tx, _event_rx) = mpsc::channel(100);
        let result = transaction.execute_with_cancellation(request, rx, event_tx).await;
        assert!(result.is_ok());
        assert_eq!(request_count.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn test_cross_origin_redirect_strips_auth_headers() {
        // Redirect from api.example.com -> s3.amazonaws.com should strip Authorization
        let responses = vec![
            MockResponse {
                status: 302,
                headers: vec![(
                    "Location".to_string(),
                    "https://s3.amazonaws.com/bucket/file.pdf".to_string(),
                )],
                body: vec![],
            },
            MockResponse { status: 200, headers: Vec::new(), body: b"PDF content".to_vec() },
        ];

        let sender = MockSender::new(responses);
        let captured = sender.captured_requests.clone();
        let transaction = HttpTransaction::new(sender);

        let request = SendableHttpRequest {
            url: "https://api.example.com/download".to_string(),
            method: "GET".to_string(),
            headers: vec![
                ("Authorization".to_string(), "Basic dXNlcjpwYXNz".to_string()),
                ("Accept".to_string(), "application/pdf".to_string()),
            ],
            options: crate::types::SendableHttpRequestOptions {
                follow_redirects: true,
                ..Default::default()
            },
            ..Default::default()
        };

        let (_tx, rx) = tokio::sync::watch::channel(false);
        let (event_tx, _event_rx) = mpsc::channel(100);
        let result = transaction.execute_with_cancellation(request, rx, event_tx).await.unwrap();
        assert_eq!(result.status, 200);

        let requests = captured.lock().await;
        assert_eq!(requests.len(), 2);

        // First request should have the Authorization header
        assert!(
            requests[0].headers.iter().any(|(k, _)| k.eq_ignore_ascii_case("authorization")),
            "First request should have Authorization header"
        );

        // Second request (to different host) should NOT have the Authorization header
        assert!(
            !requests[1].headers.iter().any(|(k, _)| k.eq_ignore_ascii_case("authorization")),
            "Redirected request to different host should NOT have Authorization header"
        );

        // Non-sensitive headers should still be present
        assert!(
            requests[1].headers.iter().any(|(k, _)| k.eq_ignore_ascii_case("accept")),
            "Non-sensitive headers should be preserved across cross-origin redirects"
        );
    }

    #[tokio::test]
    async fn test_same_origin_redirect_preserves_auth_headers() {
        // Redirect within the same host should keep Authorization
        let responses = vec![
            MockResponse {
                status: 302,
                headers: vec![(
                    "Location".to_string(),
                    "https://api.example.com/v2/download".to_string(),
                )],
                body: vec![],
            },
            MockResponse { status: 200, headers: Vec::new(), body: b"OK".to_vec() },
        ];

        let sender = MockSender::new(responses);
        let captured = sender.captured_requests.clone();
        let transaction = HttpTransaction::new(sender);

        let request = SendableHttpRequest {
            url: "https://api.example.com/v1/download".to_string(),
            method: "GET".to_string(),
            headers: vec![
                ("Authorization".to_string(), "Bearer token123".to_string()),
                ("Accept".to_string(), "application/json".to_string()),
            ],
            options: crate::types::SendableHttpRequestOptions {
                follow_redirects: true,
                ..Default::default()
            },
            ..Default::default()
        };

        let (_tx, rx) = tokio::sync::watch::channel(false);
        let (event_tx, _event_rx) = mpsc::channel(100);
        let result = transaction.execute_with_cancellation(request, rx, event_tx).await.unwrap();
        assert_eq!(result.status, 200);

        let requests = captured.lock().await;
        assert_eq!(requests.len(), 2);

        // Both requests should have the Authorization header (same host)
        assert!(
            requests[0].headers.iter().any(|(k, _)| k.eq_ignore_ascii_case("authorization")),
            "First request should have Authorization header"
        );
        assert!(
            requests[1].headers.iter().any(|(k, _)| k.eq_ignore_ascii_case("authorization")),
            "Redirected request to same host should preserve Authorization header"
        );
    }
}
