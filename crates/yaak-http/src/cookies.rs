//! Custom cookie handling for HTTP requests
//!
//! This module provides cookie storage and matching functionality that was previously
//! delegated to reqwest. It implements RFC 6265 cookie domain and path matching.

use log::debug;
use std::cmp::Reverse;
use std::net::IpAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use url::Url;
use yaak_models::models::{Cookie, CookieDomain, CookieExpires, CookieSameSite};

/// A thread-safe cookie store that can be shared across requests
#[derive(Debug, Clone)]
pub struct CookieStore {
    cookies: Arc<Mutex<Vec<Cookie>>>,
}

impl Default for CookieStore {
    fn default() -> Self {
        Self::new()
    }
}

impl CookieStore {
    /// Create a new empty cookie store
    pub fn new() -> Self {
        Self { cookies: Arc::new(Mutex::new(Vec::new())) }
    }

    /// Create a cookie store from existing cookies
    pub fn from_cookies(cookies: Vec<Cookie>) -> Self {
        Self { cookies: Arc::new(Mutex::new(cookies)) }
    }

    /// Get all cookies (for persistence)
    pub fn get_all_cookies(&self) -> Vec<Cookie> {
        self.cookies.lock().unwrap().clone()
    }

    /// Get the Cookie header value for the given URL
    pub fn get_cookie_header(&self, url: &Url) -> Option<String> {
        let cookies = self.cookies.lock().unwrap();
        let now = SystemTime::now();

        let mut matching_cookies: Vec<_> =
            cookies.iter().filter(|cookie| self.cookie_matches(cookie, url, &now)).collect();

        // RFC 6265 Section 5.4 recommends sending longer paths first.
        matching_cookies.sort_by_key(|cookie| Reverse(cookie.path.len()));

        if matching_cookies.is_empty() {
            None
        } else {
            Some(
                matching_cookies
                    .into_iter()
                    .map(|cookie| format!("{}={}", cookie.name, cookie.value))
                    .collect::<Vec<_>>()
                    .join("; "),
            )
        }
    }

    /// Parse Set-Cookie headers and add cookies to the store
    pub fn store_cookies_from_response(&self, url: &Url, set_cookie_headers: &[String]) {
        let mut cookies = self.cookies.lock().unwrap();

        for header_value in set_cookie_headers {
            if let Some(cookie) = parse_set_cookie(header_value, url) {
                // Remove any existing cookie with the same name, domain and path
                cookies.retain(|existing| !cookies_match(existing, &cookie));
                // An already expired cookie is how a server deletes one (RFC 6265 Section 5.3,
                // step 11), so it evicts the old cookie and is not stored itself.
                if is_expired(&cookie, &SystemTime::now()) {
                    debug!(
                        "Ignoring expired cookie: {} for domain {:?}",
                        cookie.name, cookie.domain
                    );
                    continue;
                }
                debug!("Storing cookie: {} for domain {:?}", cookie.name, cookie.domain);
                cookies.push(cookie);
            }
        }
    }

    /// Check if a cookie matches the given URL
    fn cookie_matches(&self, cookie: &Cookie, url: &Url, now: &SystemTime) -> bool {
        if is_expired(cookie, now) {
            return false;
        }

        // Check domain
        let url_host = match url.host_str() {
            Some(h) => h.to_lowercase(),
            None => return false,
        };

        let domain_matches = match &cookie.domain {
            CookieDomain::HostOnly(domain) => url_host == domain.to_lowercase(),
            CookieDomain::Suffix(domain) => {
                let domain_lower = domain.to_lowercase();
                url_host == domain_lower || url_host.ends_with(&format!(".{}", domain_lower))
            }
            // NotPresent and Empty should never occur in practice since we always set domain
            // when parsing Set-Cookie headers. Treat as non-matching to be safe.
            CookieDomain::NotPresent | CookieDomain::Empty => false,
        };

        if !domain_matches {
            return false;
        }

        // Secure cookies are only sent over https (loopback hosts count as secure contexts)
        if cookie.secure && url.scheme() != "https" && !is_localhost(&url_host) {
            return false;
        }

        // Check path
        let url_path = url.path();

        path_matches(url_path, &cookie.path)
    }
}

/// Check if a cookie has passed its expiry time. Uses `<=` so that `Max-Age=0`, which
/// expires at the current second, counts as expired right away.
fn is_expired(cookie: &Cookie, now: &SystemTime) -> bool {
    match &cookie.expires {
        CookieExpires::AtUtc(expiry_str) => {
            parse_cookie_date(expiry_str).is_ok_and(|expiry| expiry <= *now)
        }
        _ => false,
    }
}

/// Get a stored cookie value by name, optionally scoped to an exact stored domain.
pub fn get_cookie_value_from_jar(
    cookies: impl IntoIterator<Item = Cookie>,
    name: &str,
    domain: Option<&str>,
) -> Option<String> {
    let domain = domain.and_then(normalize_cookie_domain_filter);
    let now = SystemTime::now();

    cookies.into_iter().find_map(|cookie| {
        if cookie.name != name || is_expired(&cookie, &now) {
            return None;
        }

        if let Some(domain) = domain.as_deref() {
            if !cookie_domain_matches_filter(&cookie.domain, domain) {
                return None;
            }
        }

        Some(cookie.value)
    })
}

/// Parse name=value from a cookie string (raw_cookie format)
#[cfg(test)]
fn parse_cookie_name_value(raw_cookie: &str) -> Option<(String, String)> {
    // The raw_cookie typically looks like "name=value" or "name=value; attr1; attr2=..."
    let first_part = raw_cookie.split(';').next()?;
    let mut parts = first_part.splitn(2, '=');
    let name = parts.next()?.trim().to_string();
    let value = parts.next().unwrap_or("").trim().to_string();

    if name.is_empty() { None } else { Some((name, value)) }
}

fn normalize_cookie_domain_filter(domain: &str) -> Option<String> {
    let domain = domain.trim().trim_start_matches('.').to_lowercase();
    if domain.is_empty() { None } else { Some(domain) }
}

fn cookie_domain_matches_filter(cookie_domain: &CookieDomain, domain: &str) -> bool {
    match cookie_domain {
        CookieDomain::HostOnly(cookie_domain) | CookieDomain::Suffix(cookie_domain) => {
            normalize_cookie_domain_filter(cookie_domain).is_some_and(|d| d == domain)
        }
        CookieDomain::NotPresent | CookieDomain::Empty => false,
    }
}

/// Parse a Set-Cookie header into a Cookie
fn parse_set_cookie(header_value: &str, request_url: &Url) -> Option<Cookie> {
    let parsed = cookie::Cookie::parse(header_value).ok()?;

    // Determine domain
    let domain = if let Some(domain_attr) = parsed.domain() {
        // Domain attribute present - this is a suffix match
        let domain = domain_attr.trim_start_matches('.').to_lowercase();

        // Reject single-component domains (TLDs) except localhost
        if is_single_component_domain(&domain) && !is_localhost(&domain) {
            debug!("Rejecting cookie with single-component domain: {}", domain);
            return None;
        }

        // Reject cookies whose Domain doesn't cover the request host (RFC 6265 Section 5.3, step 6)
        let request_host = request_url.host_str().unwrap_or("").to_lowercase();
        if !host_domain_matches(&request_host, &domain) {
            debug!("Rejecting cookie with Domain={} for host {}", domain, request_host);
            return None;
        }

        CookieDomain::Suffix(domain)
    } else {
        // No domain attribute - host-only cookie
        CookieDomain::HostOnly(request_url.host_str().unwrap_or("").to_lowercase())
    };

    // Determine expiration
    let expires = if let Some(max_age) = parsed.max_age() {
        let duration = Duration::from_secs(max_age.whole_seconds().max(0) as u64);
        let expiry = SystemTime::now() + duration;
        let expiry_secs = expiry.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
        CookieExpires::AtUtc(format!("{}", expiry_secs))
    } else if let Some(expires_time) = parsed.expires() {
        match expires_time {
            cookie::Expiration::DateTime(dt) => {
                let timestamp = dt.unix_timestamp();
                CookieExpires::AtUtc(format!("{}", timestamp))
            }
            cookie::Expiration::Session => CookieExpires::SessionEnd,
        }
    } else {
        CookieExpires::SessionEnd
    };

    // Determine path
    let path = if let Some(path_attr) = parsed.path() {
        path_attr.to_string()
    } else {
        // Default path is the directory of the request URI
        default_cookie_path(request_url.path())
    };

    let same_site = parsed.same_site().map(|same_site| match same_site {
        cookie::SameSite::Strict => CookieSameSite::Strict,
        cookie::SameSite::Lax => CookieSameSite::Lax,
        cookie::SameSite::None => CookieSameSite::None,
    });

    Some(Cookie {
        name: parsed.name().to_string(),
        value: parsed.value().to_string(),
        domain,
        expires,
        path,
        secure: parsed.secure().unwrap_or(false),
        http_only: parsed.http_only().unwrap_or(false),
        same_site,
    })
}

/// Check if a request host is covered by a cookie Domain attribute (exact or subdomain match)
fn host_domain_matches(host: &str, domain: &str) -> bool {
    // IP addresses have no parent domains, so they only match exactly (RFC 6265 Section 5.1.3)
    host == domain
        || (host.parse::<IpAddr>().is_err()
            && host.strip_suffix(domain).is_some_and(|prefix| prefix.ends_with('.')))
}

/// Get the default cookie path from a request path (RFC 6265 Section 5.1.4)
fn default_cookie_path(request_path: &str) -> String {
    if request_path.is_empty() || !request_path.starts_with('/') {
        return "/".to_string();
    }

    // Find the last slash
    if let Some(last_slash) = request_path.rfind('/') {
        if last_slash == 0 { "/".to_string() } else { request_path[..last_slash].to_string() }
    } else {
        "/".to_string()
    }
}

/// Check if a request path matches a cookie path (RFC 6265 Section 5.1.4)
fn path_matches(request_path: &str, cookie_path: &str) -> bool {
    if request_path == cookie_path {
        return true;
    }

    if request_path.starts_with(cookie_path) {
        // Cookie path must end with / or the char after cookie_path in request_path must be /
        if cookie_path.ends_with('/') {
            return true;
        }
        if request_path.chars().nth(cookie_path.len()) == Some('/') {
            return true;
        }
    }

    false
}

/// Check if two cookies match (same name, domain and path, RFC 6265 Section 5.3)
fn cookies_match(a: &Cookie, b: &Cookie) -> bool {
    if a.name != b.name || a.path != b.path {
        return false;
    }

    // Check domain match
    match (&a.domain, &b.domain) {
        (CookieDomain::HostOnly(d1), CookieDomain::HostOnly(d2)) => {
            d1.to_lowercase() == d2.to_lowercase()
        }
        (CookieDomain::Suffix(d1), CookieDomain::Suffix(d2)) => {
            d1.to_lowercase() == d2.to_lowercase()
        }
        _ => false,
    }
}

/// Parse a cookie date string (Unix timestamp in our format)
fn parse_cookie_date(date_str: &str) -> Result<SystemTime, ()> {
    let timestamp: i64 = date_str.parse().map_err(|_| ())?;
    let duration = Duration::from_secs(timestamp.max(0) as u64);
    Ok(UNIX_EPOCH + duration)
}

/// Check if a domain is a single-component domain (TLD)
/// e.g., "com", "org", "net" - domains without any dots
fn is_single_component_domain(domain: &str) -> bool {
    // Empty or only dots
    let trimmed = domain.trim_matches('.');
    if trimmed.is_empty() {
        return true;
    }
    // IPv6 addresses use colons, not dots - don't consider them single-component
    if domain.contains(':') {
        return false;
    }
    !trimmed.contains('.')
}

/// Check if a domain is localhost or a localhost variant
fn is_localhost(domain: &str) -> bool {
    let lower = domain.to_lowercase();
    lower == "localhost"
        || lower.ends_with(".localhost")
        || lower == "127.0.0.1"
        || lower == "::1"
        || lower == "[::1]"
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cookie(raw_cookie: &str, domain: CookieDomain) -> Cookie {
        let (name, value) = parse_cookie_name_value(raw_cookie).unwrap();
        Cookie {
            name,
            value,
            domain,
            expires: CookieExpires::SessionEnd,
            path: "/".to_string(),
            secure: false,
            http_only: false,
            same_site: None,
        }
    }

    #[test]
    fn test_parse_cookie_name_value() {
        assert_eq!(
            parse_cookie_name_value("session=abc123"),
            Some(("session".to_string(), "abc123".to_string()))
        );
        assert_eq!(
            parse_cookie_name_value("name=value; Path=/; HttpOnly"),
            Some(("name".to_string(), "value".to_string()))
        );
        assert_eq!(parse_cookie_name_value("empty="), Some(("empty".to_string(), "".to_string())));
        assert_eq!(parse_cookie_name_value(""), None);
    }

    #[test]
    fn test_path_matches() {
        assert!(path_matches("/", "/"));
        assert!(path_matches("/foo", "/"));
        assert!(path_matches("/foo/bar", "/foo"));
        assert!(path_matches("/foo/bar", "/foo/"));
        assert!(!path_matches("/foobar", "/foo"));
        assert!(!path_matches("/foo", "/foo/bar"));
    }

    #[test]
    fn test_default_cookie_path() {
        assert_eq!(default_cookie_path("/"), "/");
        assert_eq!(default_cookie_path("/foo"), "/");
        assert_eq!(default_cookie_path("/foo/bar"), "/foo");
        assert_eq!(default_cookie_path("/foo/bar/baz"), "/foo/bar");
        assert_eq!(default_cookie_path(""), "/");
    }

    #[test]
    fn test_cookie_store_basic() {
        let store = CookieStore::new();
        let url = Url::parse("https://example.com/path").unwrap();

        // Initially empty
        assert!(store.get_cookie_header(&url).is_none());

        // Add a cookie
        store.store_cookies_from_response(&url, &["session=abc123".to_string()]);

        // Should now have the cookie
        let header = store.get_cookie_header(&url);
        assert_eq!(header, Some("session=abc123".to_string()));
    }

    #[test]
    fn test_secure_cookie_not_sent_over_http() {
        let store = CookieStore::new();
        let https_url = Url::parse("https://example.com/").unwrap();
        store.store_cookies_from_response(&https_url, &["token=abc; Secure".to_string()]);

        // Sent over https
        assert_eq!(store.get_cookie_header(&https_url), Some("token=abc".to_string()));

        // Never sent over plain http
        let http_url = Url::parse("http://example.com/").unwrap();
        assert!(store.get_cookie_header(&http_url).is_none());

        // Loopback hosts are treated as a secure context
        let local_url = Url::parse("http://localhost:3000/").unwrap();
        store.store_cookies_from_response(&local_url, &["local=1; Secure".to_string()]);
        assert_eq!(store.get_cookie_header(&local_url), Some("local=1".to_string()));
    }

    #[test]
    fn test_cookie_domain_matching() {
        let store = CookieStore::new();
        let url = Url::parse("https://example.com/").unwrap();

        // Cookie with domain attribute (suffix match)
        store.store_cookies_from_response(
            &url,
            &["domain_cookie=value; Domain=example.com".to_string()],
        );

        // Should match example.com
        assert!(store.get_cookie_header(&url).is_some());

        // Should match subdomain
        let subdomain_url = Url::parse("https://sub.example.com/").unwrap();
        assert!(store.get_cookie_header(&subdomain_url).is_some());

        // Should not match different domain
        let other_url = Url::parse("https://other.com/").unwrap();
        assert!(store.get_cookie_header(&other_url).is_none());
    }

    #[test]
    fn test_cookies_with_different_paths_do_not_overwrite_each_other() {
        let store = CookieStore::new();
        let url = Url::parse("https://example.com/").unwrap();

        store.store_cookies_from_response(
            &url,
            &[
                "token=a; Path=/a".to_string(),
                "token=b; Path=/b".to_string(),
            ],
        );

        assert_eq!(store.get_all_cookies().len(), 2);
        let a_url = Url::parse("https://example.com/a").unwrap();
        let b_url = Url::parse("https://example.com/b").unwrap();
        assert_eq!(store.get_cookie_header(&a_url), Some("token=a".to_string()));
        assert_eq!(store.get_cookie_header(&b_url), Some("token=b".to_string()));

        // Same name, domain and path still replaces the existing cookie
        store.store_cookies_from_response(&url, &["token=c; Path=/a".to_string()]);
        assert_eq!(store.get_all_cookies().len(), 2);
        assert_eq!(store.get_cookie_header(&a_url), Some("token=c".to_string()));
    }

    #[test]
    fn test_cookie_header_orders_longer_paths_first() {
        let store = CookieStore::new();
        let url = Url::parse("https://example.com/api/items").unwrap();
        store.store_cookies_from_response(
            &url,
            &[
                "token=root; Path=/".to_string(),
                "token=api; Path=/api".to_string(),
            ],
        );

        assert_eq!(store.get_cookie_header(&url).as_deref(), Some("token=api; token=root"));
    }

    #[test]
    fn test_cookie_path_matching() {
        let store = CookieStore::new();
        let url = Url::parse("https://example.com/api/v1").unwrap();

        // Cookie with path
        store.store_cookies_from_response(&url, &["api_cookie=value; Path=/api".to_string()]);

        // Should match /api/v1
        assert!(store.get_cookie_header(&url).is_some());

        // Should match /api
        let api_url = Url::parse("https://example.com/api").unwrap();
        assert!(store.get_cookie_header(&api_url).is_some());

        // Should not match /other
        let other_url = Url::parse("https://example.com/other").unwrap();
        assert!(store.get_cookie_header(&other_url).is_none());
    }

    #[test]
    fn test_cookie_replacement() {
        let store = CookieStore::new();
        let url = Url::parse("https://example.com/").unwrap();

        // Add a cookie
        store.store_cookies_from_response(&url, &["session=old".to_string()]);
        assert_eq!(store.get_cookie_header(&url), Some("session=old".to_string()));

        // Replace with new value
        store.store_cookies_from_response(&url, &["session=new".to_string()]);
        assert_eq!(store.get_cookie_header(&url), Some("session=new".to_string()));

        // Should only have one cookie
        assert_eq!(store.get_all_cookies().len(), 1);
    }

    #[test]
    fn test_get_cookie_value_preserves_name_only_first_match() {
        let cookies = vec![
            cookie("co-auth=", CookieDomain::HostOnly("foo.example.com".to_string())),
            cookie("co-auth=token", CookieDomain::Suffix("example.com".to_string())),
        ];

        assert_eq!(get_cookie_value_from_jar(cookies, "co-auth", None), Some("".to_string()));
    }

    #[test]
    fn test_get_cookie_value_matches_domain() {
        let cookies = vec![
            cookie("co-auth=", CookieDomain::HostOnly("foo.example.com".to_string())),
            cookie("co-auth=token", CookieDomain::Suffix("example.com".to_string())),
        ];

        assert_eq!(
            get_cookie_value_from_jar(cookies, "co-auth", Some("example.com")),
            Some("token".to_string())
        );
    }

    #[test]
    fn test_get_cookie_value_normalizes_domain_filter() {
        let cookies = vec![cookie(
            "co-auth=token",
            CookieDomain::Suffix("Example.COM".to_string()),
        )];

        assert_eq!(
            get_cookie_value_from_jar(cookies, "co-auth", Some(" .example.com ")),
            Some("token".to_string())
        );
    }

    #[test]
    fn test_get_cookie_value_requires_exact_stored_domain_match() {
        let cookies = vec![cookie(
            "co-auth=token",
            CookieDomain::HostOnly("foo.example.com".to_string()),
        )];

        assert_eq!(get_cookie_value_from_jar(cookies, "co-auth", Some("example.com")), None);
    }

    #[test]
    fn test_expired_set_cookie_deletes_stored_cookie() {
        // RFC 6265 Section 5.3 step 11: a cookie that is already expired evicts the
        // matching cookie and is not stored itself.
        let url = Url::parse("https://example.com/").unwrap();
        for deletion in [
            "session=gone; Max-Age=0",
            "session=gone; Expires=Thu, 01 Jan 1970 00:00:00 GMT",
        ] {
            let store = CookieStore::new();
            store.store_cookies_from_response(&url, &["session=abc".to_string()]);
            assert_eq!(store.get_cookie_header(&url), Some("session=abc".to_string()));

            store.store_cookies_from_response(&url, &[deletion.to_string()]);

            assert!(store.get_cookie_header(&url).is_none(), "{deletion}");
            assert!(store.get_all_cookies().is_empty(), "{deletion}");
        }
    }

    #[test]
    fn test_get_cookie_value_ignores_expired_cookies() {
        let mut expired = cookie("session=old", CookieDomain::HostOnly("example.com".to_string()));
        expired.expires = CookieExpires::AtUtc("1".to_string());
        let mut live = cookie("other=new", CookieDomain::HostOnly("example.com".to_string()));
        live.expires = CookieExpires::AtUtc("4102444800".to_string());

        assert_eq!(get_cookie_value_from_jar(vec![expired], "session", None), None);
        assert_eq!(get_cookie_value_from_jar(vec![live], "other", None), Some("new".to_string()));
    }

    #[test]
    fn test_is_single_component_domain() {
        // Single-component domains (TLDs)
        assert!(is_single_component_domain("com"));
        assert!(is_single_component_domain("org"));
        assert!(is_single_component_domain("net"));
        assert!(is_single_component_domain("localhost")); // Still single-component, but allowed separately

        // Multi-component domains
        assert!(!is_single_component_domain("example.com"));
        assert!(!is_single_component_domain("sub.example.com"));
        assert!(!is_single_component_domain("co.uk"));

        // Edge cases
        assert!(is_single_component_domain("")); // Empty is treated as single-component
        assert!(is_single_component_domain(".")); // Only dots
        assert!(is_single_component_domain("..")); // Only dots

        // IPv6 addresses (have colons, not dots)
        assert!(!is_single_component_domain("::1")); // IPv6 localhost
        assert!(!is_single_component_domain("[::1]")); // Bracketed IPv6
        assert!(!is_single_component_domain("2001:db8::1")); // IPv6 address
    }

    #[test]
    fn test_is_localhost() {
        // Localhost variants
        assert!(is_localhost("localhost"));
        assert!(is_localhost("LOCALHOST")); // Case-insensitive
        assert!(is_localhost("sub.localhost"));
        assert!(is_localhost("app.sub.localhost"));

        // IP localhost
        assert!(is_localhost("127.0.0.1"));
        assert!(is_localhost("::1"));
        assert!(is_localhost("[::1]"));

        // Not localhost
        assert!(!is_localhost("example.com"));
        assert!(!is_localhost("localhost.com")); // .com domain, not localhost
        assert!(!is_localhost("notlocalhost"));
    }

    #[test]
    fn test_reject_tld_cookies() {
        let store = CookieStore::new();
        let url = Url::parse("https://example.com/").unwrap();

        // Try to set a cookie with Domain=com (TLD)
        store.store_cookies_from_response(&url, &["bad=cookie; Domain=com".to_string()]);

        // Should be rejected - no cookies stored
        assert_eq!(store.get_all_cookies().len(), 0);
        assert!(store.get_cookie_header(&url).is_none());
    }

    #[test]
    fn test_reject_cookie_domain_not_covering_host() {
        let store = CookieStore::new();
        let url = Url::parse("https://example.com/").unwrap();

        // Domain=other.com does not cover example.com, so the cookie must be rejected
        store.store_cookies_from_response(&url, &["bad=cookie; Domain=other.com".to_string()]);
        // Sibling-suffix lookalike must also be rejected
        store.store_cookies_from_response(&url, &["bad2=cookie; Domain=ample.com".to_string()]);
        assert_eq!(store.get_all_cookies().len(), 0);

        // A parent domain of the request host is still accepted
        let sub = Url::parse("https://api.example.com/").unwrap();
        store.store_cookies_from_response(&sub, &["ok=1; Domain=example.com".to_string()]);
        assert_eq!(store.get_all_cookies().len(), 1);
    }

    #[test]
    fn test_ip_host_requires_exact_cookie_domain() {
        let store = CookieStore::new();
        let url = Url::parse("http://127.0.0.1/").unwrap();

        // A dotted tail of an IP address is not a parent domain
        store.store_cookies_from_response(&url, &["bad=cookie; Domain=0.0.1".to_string()]);
        assert_eq!(store.get_all_cookies().len(), 0);

        // The exact IP address is still accepted, and is not sent to another one
        store.store_cookies_from_response(&url, &["ok=1; Domain=127.0.0.1".to_string()]);
        assert_eq!(store.get_cookie_header(&url), Some("ok=1".to_string()));
        let other = Url::parse("http://10.0.0.1/").unwrap();
        assert!(store.get_cookie_header(&other).is_none());
    }

    #[test]
    fn test_allow_localhost_cookies() {
        let store = CookieStore::new();
        let url = Url::parse("http://localhost:3000/").unwrap();

        // Cookie with Domain=localhost should be allowed
        store.store_cookies_from_response(&url, &["session=abc; Domain=localhost".to_string()]);

        // Should be accepted
        assert_eq!(store.get_all_cookies().len(), 1);
        assert!(store.get_cookie_header(&url).is_some());
    }

    #[test]
    fn test_allow_127_0_0_1_cookies() {
        let store = CookieStore::new();
        let url = Url::parse("http://127.0.0.1:8080/").unwrap();

        // Cookie without Domain attribute (host-only) should work
        store.store_cookies_from_response(&url, &["session=xyz".to_string()]);

        // Should be accepted
        assert_eq!(store.get_all_cookies().len(), 1);
        assert!(store.get_cookie_header(&url).is_some());
    }

    #[test]
    fn test_allow_normal_domain_cookies() {
        let store = CookieStore::new();
        let url = Url::parse("https://example.com/").unwrap();

        // Cookie with valid domain should be allowed
        store.store_cookies_from_response(&url, &["session=abc; Domain=example.com".to_string()]);

        // Should be accepted
        assert_eq!(store.get_all_cookies().len(), 1);
        assert!(store.get_cookie_header(&url).is_some());
    }
}
