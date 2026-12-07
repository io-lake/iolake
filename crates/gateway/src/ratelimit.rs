//! Per-bucket and per-tenant request rate limits, a sibling of `admission`.
//!
//! `admission` sheds load when the gateway itself is strained (memory, in-flight
//! requests). This layer caps the request *rate* of one bucket, and of one
//! tenant's buckets together, so a noisy bucket or tenant can't starve the
//! rest. Both refuse with `503 SlowDown` and `Retry-After`: that is the code S3
//! clients treat as throttling and back off on (a `429` makes most SDKs fail
//! the request instead of retrying it).
//!
//! One token bucket per limited bucket and per limited tenant (`rate` req/s,
//! `burst`), per gateway: a cluster of N gateways allows `rate × N`. A request
//! needs a token from every limit that applies, and takes none unless it gets
//! them all. The configured limits are read from the cache authorization uses,
//! so a request costs no extra meta call. A bucket or tenant with no limit set,
//! or whose meta can't be read, is never limited.
//!
//! A token bucket that has refilled to its burst holds no state a fresh one
//! wouldn't, so idle entries are swept: memory stays bounded by the buckets and
//! tenants limited in the last few seconds, and a deleted bucket's entry goes.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::LazyLock;
use std::time::{Duration, Instant};

use axum::extract::{Request, State};
use axum::http::{HeaderValue, Method, StatusCode, Uri, header};
use axum::middleware::Next;
use axum::response::Response;
use iolake_common::histogram::CounterVec;
use parking_lot::Mutex;

use crate::s3::AppState;

static REJECTED: LazyLock<CounterVec> = LazyLock::new(CounterVec::new);

/// Requests refused by a rate limit, for `/metrics`.
pub fn render(out: &mut String) {
    REJECTED.render(
        out,
        "iolake_gateway_rate_limited_total",
        "Requests refused with 503 SlowDown by a configured rate limit, by scope (bucket or tenant) and name",
    );
}

/// How often idle (full) token buckets are swept out.
const SWEEP_EVERY: Duration = Duration::from_secs(30);

/// What a limit applies to. Buckets and tenants have separate name spaces.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Scope {
    Bucket,
    Tenant,
}

impl Scope {
    const fn label(self) -> &'static str {
        match self {
            Self::Bucket => "bucket",
            Self::Tenant => "tenant",
        }
    }
}

/// One limit a request is held to: `rate` req/s with `burst` (both > 0).
#[derive(Clone, Copy, Debug)]
pub struct Limit<'a> {
    pub scope: Scope,
    pub name: &'a str,
    pub rate: f64,
    pub burst: f64,
}

/// One token bucket's state.
struct TokenBucket {
    tokens: f64,
    last: Instant,
    /// The rate and burst it was last used with, to tell when it is full.
    rate: f64,
    burst: f64,
}

impl TokenBucket {
    /// Tokens at `now`, after refilling since `last`.
    fn refilled(&self, now: Instant, rate: f64, burst: f64) -> f64 {
        let elapsed = now.saturating_duration_since(self.last).as_secs_f64();
        (self.tokens + elapsed * rate).min(burst)
    }
}

struct Table {
    buckets: HashMap<(Scope, String), TokenBucket>,
    last_sweep: Instant,
}

/// This gateway's token buckets.
#[derive(Clone)]
pub struct Limiters(Arc<Mutex<Table>>);

impl Default for Limiters {
    fn default() -> Self {
        Self(Arc::new(Mutex::new(Table {
            buckets: HashMap::new(),
            last_sweep: Instant::now(),
        })))
    }
}

impl Limiters {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Take one token from every limit in `limits`, or none of them.
    /// `Ok(())` = allowed; `Err((i, secs))` = refused by `limits[i]`, the first
    /// that has no token, with how long until it has one.
    fn take_all(&self, limits: &[Limit<'_>], now: Instant) -> Result<(), (usize, f64)> {
        let mut table = self.0.lock();
        if now.saturating_duration_since(table.last_sweep) >= SWEEP_EVERY {
            table.last_sweep = now;
            table
                .buckets
                .retain(|_, b| b.refilled(now, b.rate, b.burst) < b.burst);
        }
        // Check every limit first, so a refusal by one spends no other's token.
        for (i, l) in limits.iter().enumerate() {
            let tokens = table
                .buckets
                .get(&(l.scope, l.name.to_string()))
                .map_or(l.burst, |b| b.refilled(now, l.rate, l.burst));
            if tokens < 1.0 {
                return Err((i, (1.0 - tokens) / l.rate));
            }
        }
        for l in limits {
            let key = (l.scope, l.name.to_string());
            let tokens = table
                .buckets
                .get(&key)
                .map_or(l.burst, |b| b.refilled(now, l.rate, l.burst));
            table.buckets.insert(
                key,
                TokenBucket {
                    tokens: tokens - 1.0,
                    last: now,
                    rate: l.rate,
                    burst: l.burst,
                },
            );
        }
        Ok(())
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.0.lock().buckets.len()
    }
}

/// Layer state: the app (for the cached limit reads) and this gateway's buckets.
pub struct RateLimitState {
    pub app: Arc<AppState>,
    limiters: Limiters,
}

impl RateLimitState {
    #[must_use]
    pub fn new(app: Arc<AppState>) -> Arc<Self> {
        Arc::new(Self {
            app,
            limiters: Limiters::new(),
        })
    }

    /// `None` if a request to `bucket` may go ahead; otherwise the `503
    /// SlowDown` to answer. Shared by the S3 layer and browser form uploads.
    pub async fn check(&self, bucket: &str) -> Option<Response> {
        let scope = crate::authz::bucket_scope(&self.app, bucket).await?;
        let tenant_limit = if scope.tenant.is_empty() {
            None
        } else {
            crate::authz::tenant_rate_limit(&self.app, &scope.tenant).await
        };
        let mut limits = Vec::with_capacity(2);
        // The bucket's own limit first: when both are out, it is the one reported.
        if let Some((rate, burst)) = scope.rate_limit {
            limits.push(limit(Scope::Bucket, bucket, rate, burst));
        }
        if let Some((rate, burst)) = tenant_limit {
            limits.push(limit(Scope::Tenant, &scope.tenant, rate, burst));
        }
        if limits.is_empty() {
            return None;
        }
        match self.limiters.take_all(&limits, Instant::now()) {
            Ok(()) => None,
            Err((i, retry)) => Some(slow_down(&limits[i], retry)),
        }
    }
}

/// A limit of `rate` req/s; a burst of 0 means "equals the rate".
#[allow(clippy::cast_precision_loss)] // rate/burst are small request counts
fn limit(scope: Scope, name: &str, rate: u64, burst: u64) -> Limit<'_> {
    let burst = if burst == 0 { rate } else { burst }.max(1);
    Limit {
        scope,
        name,
        rate: rate as f64,
        burst: burst as f64,
    }
}

/// The bucket a request addresses, or `None` for a request with no single bucket
/// (service-level routes, `ListAllMyBuckets`). The URI is already path-style here
/// (`addressing::rewrite` ran), so `classify` resolves both addressing styles.
fn bucket_of(method: &Method, uri: &Uri) -> Option<String> {
    match crate::authz::classify(method, uri.path(), uri.query().unwrap_or("")) {
        crate::authz::Authz::Check { bucket, .. } if !bucket.is_empty() => Some(bucket),
        _ => None,
    }
}

/// `503 SlowDown` with `Retry-After` and the limit that was hit.
#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // retry seconds: small, non-negative
fn slow_down(hit: &Limit<'_>, retry_after: f64) -> Response {
    let scope = hit.scope.label();
    REJECTED.inc(&format!("scope=\"{scope}\",name=\"{}\"", hit.name));
    let secs = retry_after.ceil().max(1.0) as u64;
    let message = match hit.scope {
        Scope::Bucket => "Reduce your request rate: the bucket's request rate limit was reached.",
        Scope::Tenant => "Reduce your request rate: the tenant's request rate limit was reached.",
    };
    let mut resp =
        crate::s3::S3Error::xml_response("SlowDown", message, StatusCode::SERVICE_UNAVAILABLE);
    let h = resp.headers_mut();
    if let Ok(v) = HeaderValue::from_str(&secs.to_string()) {
        h.insert(header::RETRY_AFTER, v);
    }
    if let Ok(v) = HeaderValue::from_str(&(hit.rate as u64).to_string()) {
        h.insert("x-ratelimit-limit", v);
    }
    h.insert("x-ratelimit-scope", HeaderValue::from_static(scope));
    resp
}

/// Refuses a request over its bucket's or its tenant's configured rate with
/// `503 SlowDown`. Runs after authorization, before the body is read.
pub async fn rate_limit_layer(
    State(state): State<Arc<RateLimitState>>,
    request: Request,
    next: Next,
) -> Response {
    if let Some(bucket) = bucket_of(request.method(), request.uri())
        && let Some(refused) = state.check(&bucket).await
    {
        return refused;
    }
    next.run(request).await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn b(name: &str, rate: f64, burst: f64) -> Limit<'_> {
        Limit {
            scope: Scope::Bucket,
            name,
            rate,
            burst,
        }
    }

    fn t(name: &str, rate: f64, burst: f64) -> Limit<'_> {
        Limit {
            scope: Scope::Tenant,
            name,
            rate,
            burst,
        }
    }

    #[test]
    fn a_full_bucket_allows_up_to_its_burst_then_refuses() {
        let l = Limiters::new();
        let now = Instant::now();
        for _ in 0..3 {
            assert!(l.take_all(&[b("b", 1.0, 3.0)], now).is_ok());
        }
        assert!(l.take_all(&[b("b", 1.0, 3.0)], now).is_err());
    }

    #[test]
    fn a_refusal_asks_to_wait_for_one_token() {
        let l = Limiters::new();
        let now = Instant::now();
        assert!(l.take_all(&[b("b", 2.0, 1.0)], now).is_ok());
        // Empty now; at 2 req/s the next token is 0.5s away.
        let (i, retry) = l.take_all(&[b("b", 2.0, 1.0)], now).unwrap_err();
        assert_eq!(i, 0);
        assert!((retry - 0.5).abs() < 1e-9, "retry was {retry}");
    }

    #[test]
    fn tokens_refill_over_time() {
        let l = Limiters::new();
        let now = Instant::now();
        assert!(l.take_all(&[b("b", 5.0, 1.0)], now).is_ok());
        assert!(l.take_all(&[b("b", 5.0, 1.0)], now).is_err());
        // 0.2s at 5 req/s is one token.
        let later = now + Duration::from_millis(200);
        assert!(l.take_all(&[b("b", 5.0, 1.0)], later).is_ok());
    }

    #[test]
    fn buckets_tenants_and_names_are_isolated() {
        let l = Limiters::new();
        let now = Instant::now();
        assert!(l.take_all(&[b("a", 1.0, 1.0)], now).is_ok());
        assert!(l.take_all(&[b("a", 1.0, 1.0)], now).is_err());
        // Another bucket, and a tenant of the same name, have their own allowance.
        assert!(l.take_all(&[b("c", 1.0, 1.0)], now).is_ok());
        assert!(l.take_all(&[t("a", 1.0, 1.0)], now).is_ok());
    }

    #[test]
    fn a_tenant_refusal_spends_no_bucket_token() {
        let l = Limiters::new();
        let now = Instant::now();
        // The tenant allows one request, its bucket two.
        let limits = [b("b", 1.0, 2.0), t("acme", 1.0, 1.0)];
        assert!(l.take_all(&limits, now).is_ok());
        let (i, _) = l.take_all(&limits, now).unwrap_err();
        assert_eq!(i, 1, "refused by the tenant");
        // The refused request took nothing from the bucket: one token is left.
        assert!(l.take_all(&[b("b", 1.0, 2.0)], now).is_ok());
        assert!(l.take_all(&[b("b", 1.0, 2.0)], now).is_err());
    }

    #[test]
    fn the_bucket_is_reported_when_both_are_out() {
        let l = Limiters::new();
        let now = Instant::now();
        let limits = [b("b", 1.0, 1.0), t("acme", 1.0, 1.0)];
        assert!(l.take_all(&limits, now).is_ok());
        assert_eq!(l.take_all(&limits, now).unwrap_err().0, 0);
    }

    #[test]
    fn idle_entries_are_swept_once_full() {
        let l = Limiters::new();
        let now = Instant::now();
        assert!(l.take_all(&[b("idle", 10.0, 10.0)], now).is_ok());
        assert!(l.take_all(&[b("busy", 0.001, 1.0)], now).is_ok());
        assert_eq!(l.len(), 2);
        // A sweep later: "idle" has refilled (gone), "busy" is still empty (kept).
        let later = now + SWEEP_EVERY;
        assert!(l.take_all(&[t("other", 1.0, 1.0)], later).is_ok());
        let table = l.0.lock();
        assert!(!table.buckets.contains_key(&(Scope::Bucket, "idle".into())));
        assert!(table.buckets.contains_key(&(Scope::Bucket, "busy".into())));
    }

    #[test]
    fn a_refusal_is_503_slow_down_with_retry_after() {
        let resp = slow_down(&b("b", 100.0, 100.0), 0.2);
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(resp.headers().get(header::RETRY_AFTER).unwrap(), "1");
        assert_eq!(resp.headers().get("x-ratelimit-limit").unwrap(), "100");
        assert_eq!(resp.headers().get("x-ratelimit-scope").unwrap(), "bucket");
        let tenant = slow_down(&t("acme", 5.0, 5.0), 2.5);
        assert_eq!(tenant.headers().get(header::RETRY_AFTER).unwrap(), "3");
        assert_eq!(tenant.headers().get("x-ratelimit-scope").unwrap(), "tenant");
    }

    #[test]
    fn a_zero_burst_equals_the_rate() {
        let l = limit(Scope::Bucket, "b", 7, 0);
        assert!((l.burst - 7.0).abs() < f64::EPSILON);
    }
}
