//! Request rate limits per bucket and per tenant.
//!
//! A request over its bucket's or its tenant's configured rate is refused with
//! `503 SlowDown` and `Retry-After` (the code S3 SDKs back off on), a bucket or
//! tenant with no limit is never touched, and only the right admin may set one:
//! a bucket's limit by its tenant's admin, a tenant's by the system admin only.

use std::time::Instant;

use iolake_e2e::{Cluster, Response};
use serde_json::json;

/// Fire `n` signed GETs at `/{bucket}/k` back to back. Every answer is a 200 or
/// a `503 SlowDown` naming the limit's `scope`; returns how many got through
/// and the seconds the burst took.
fn hammer(c: &Cluster, bucket: &str, n: u32, scope: &str) -> (u32, f64) {
    let start = Instant::now();
    let mut passed = 0;
    for _ in 0..n {
        let r = c.request("GET", &format!("/{bucket}/k"), b"");
        if r.status == 200 {
            passed += 1;
        } else {
            assert_slow_down(&r, scope);
        }
    }
    (passed, start.elapsed().as_secs_f64())
}

#[track_caller]
fn assert_slow_down(r: &Response, scope: &str) {
    assert_eq!(r.status, 503, "a refusal is a 503: {}", r.text());
    assert!(
        r.text().contains("<Code>SlowDown</Code>"),
        "S3's throttle code, so SDKs back off: {}",
        r.text()
    );
    let retry: u64 = r
        .header("retry-after")
        .expect("Retry-After")
        .parse()
        .expect("Retry-After is whole seconds");
    assert!(retry >= 1, "Retry-After {retry}");
    assert_eq!(r.header("x-ratelimit-scope").as_deref(), Some(scope));
}

/// How many requests a `rate`/`burst` limit can let through in `secs`: the
/// burst, plus what refilled meanwhile.
fn allowance(rate: f64, burst: u32, secs: f64) -> u32 {
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let refilled = (rate * secs).floor() as u32;
    burst + refilled
}

fn put_object(c: &Cluster, bucket: &str) {
    c.request("PUT", &format!("/{bucket}/k"), b"x").expect_ok();
}

/// A tenant with an admin and a plain user: `(admin keys, user keys)`.
fn tenant_with_users(c: &Cluster, tenant: &str) -> ((String, String), (String, String)) {
    c.json(
        "POST",
        "/_admin/tenants",
        json!({"name": tenant, "display_name": tenant, "enabled": true}),
    )
    .expect_ok();
    let mut keys = Vec::new();
    for role in ["admin", "user"] {
        let user = c.json(
            "POST",
            "/_admin/users",
            json!({"display_name": format!("{tenant}-{role}"), "tenant": tenant}),
        );
        user.expect_ok();
        let user_id = user.json()["user_id"].as_str().unwrap().to_string();
        if role == "admin" {
            c.json(
                "POST",
                &format!("/_admin/tenants/{tenant}/admins"),
                json!({"user_id": user_id}),
            )
            .expect_ok();
        }
        let key = c.json(
            "POST",
            &format!("/_admin/users/{user_id}/access-keys"),
            json!({}),
        );
        key.expect_ok();
        let k = key.json();
        keys.push((
            k["access_key_id"].as_str().unwrap().to_string(),
            k["secret_access_key"].as_str().unwrap().to_string(),
        ));
    }
    let user = keys.pop().unwrap();
    (keys.pop().unwrap(), user)
}

fn put_as(
    c: &Cluster,
    (ak, sk): &(String, String),
    path: &str,
    body: &serde_json::Value,
) -> Response {
    c.request_as("PUT", path, body.to_string().as_bytes(), ak, sk)
}

#[test]
fn a_bucket_over_its_rate_is_slowed_down_and_others_are_not() {
    let c = Cluster::start();
    for b in ["rated", "free"] {
        c.json("POST", "/_admin/buckets", json!({ "name": b }))
            .expect_ok();
        put_object(&c, b);
    }

    // 1 req/s with a burst of 3: a tight loop of 10 gets the burst through,
    // plus at most what refilled while it ran; the rest are SlowDown.
    c.json(
        "PUT",
        "/_admin/buckets/rated/rate-limit",
        json!({ "rps": 1, "burst": 3 }),
    )
    .expect(204);
    let limit = c.request("GET", "/_admin/buckets/rated/rate-limit", b"");
    limit.expect_ok();
    assert_eq!(limit.json(), json!({ "rps": 1, "burst": 3 }));

    let (passed, secs) = hammer(&c, "rated", 10, "bucket");
    assert!(
        (3..=allowance(1.0, 3, secs)).contains(&passed),
        "{passed} of 10 passed in {secs:.2}s; the limit allows 3 + 1/s"
    );
    assert!(passed < 10, "a bucket over its rate must be slowed down");

    let (passed, _) = hammer(&c, "free", 10, "bucket");
    assert_eq!(passed, 10, "a bucket with no limit is never slowed down");

    // Clearing the limit lets every request through again.
    c.json(
        "PUT",
        "/_admin/buckets/rated/rate-limit",
        json!({ "rps": 0, "burst": 0 }),
    )
    .expect(204);
    let (passed, _) = hammer(&c, "rated", 10, "bucket");
    assert_eq!(passed, 10, "a cleared limit stops throttling");
}

#[test]
fn a_tenant_limit_covers_all_its_buckets_and_not_other_tenants() {
    let c = Cluster::start();
    for t in ["acme", "globex"] {
        c.json(
            "POST",
            "/_admin/tenants",
            json!({ "name": t, "display_name": t, "enabled": true }),
        )
        .expect_ok();
    }
    for (name, tenant) in [
        ("acme-a", "acme"),
        ("acme-b", "acme"),
        ("globex-a", "globex"),
    ] {
        c.json(
            "POST",
            "/_admin/buckets",
            json!({ "name": name, "tenant": tenant }),
        )
        .expect_ok();
        put_object(&c, name);
    }

    // A burst of 2 for the whole acme tenant, nothing for globex.
    c.json(
        "PUT",
        "/_admin/tenants/acme/rate-limit",
        json!({ "rps": 1, "burst": 2 }),
    )
    .expect(204);

    // The ceiling is shared: 5 requests to each of acme's buckets together get
    // no more than the tenant's one allowance through.
    let start = Instant::now();
    let (a, _) = hammer(&c, "acme-a", 5, "tenant");
    let (b, _) = hammer(&c, "acme-b", 5, "tenant");
    let secs = start.elapsed().as_secs_f64();
    assert!(
        (2..=allowance(1.0, 2, secs)).contains(&(a + b)),
        "{a} + {b} of 10 passed in {secs:.2}s; the tenant allows 2 + 1/s"
    );

    let (passed, _) = hammer(&c, "globex-a", 10, "tenant");
    assert_eq!(passed, 10, "another tenant is unaffected");

    // A tenant updated as a whole (as the console saves it) takes its new
    // limit at once on this gateway: clearing it there lets acme through.
    let mut tenant = c.request("GET", "/_admin/tenants/acme", b"").json();
    assert_eq!(tenant["rate_limit_rps"], 1);
    tenant["rate_limit_rps"] = json!(0);
    tenant["rate_limit_burst"] = json!(0);
    c.json("PUT", "/_admin/tenants/acme", tenant).expect_ok();
    let (passed, _) = hammer(&c, "acme-a", 10, "tenant");
    assert_eq!(passed, 10, "a cleared tenant limit holds at once");
}

#[test]
fn only_a_tenant_admin_sets_its_buckets_limit_and_only_the_system_admin_its_tenants() {
    let c = Cluster::start();
    let (acme_admin, acme_user) = tenant_with_users(&c, "acme");
    let (globex_admin, _) = tenant_with_users(&c, "globex");
    for (name, tenant) in [("acme-data", "acme"), ("globex-data", "globex")] {
        c.json(
            "POST",
            "/_admin/buckets",
            json!({ "name": name, "tenant": tenant }),
        )
        .expect_ok();
    }
    let limit = json!({ "rps": 5, "burst": 5 });

    // A tenant admin sets its own buckets' limits, and reads its tenant's.
    put_as(
        &c,
        &acme_admin,
        "/_admin/buckets/acme-data/rate-limit",
        &limit,
    )
    .expect(204);
    let (ak, sk) = &acme_admin;
    c.request_as("GET", "/_admin/tenants/acme/rate-limit", b"", ak, sk)
        .expect_ok();

    // Not another tenant's bucket.
    let r = put_as(
        &c,
        &acme_admin,
        "/_admin/buckets/globex-data/rate-limit",
        &limit,
    );
    assert_eq!(r.status, 403, "another tenant's bucket: {}", r.text());

    // A plain user of the tenant sets no limit at all.
    let r = put_as(
        &c,
        &acme_user,
        "/_admin/buckets/acme-data/rate-limit",
        &limit,
    );
    assert_eq!(r.status, 403, "a non-admin: {}", r.text());

    // A tenant's limit is its ceiling: its own admin can't raise or clear it,
    // nor set another's. Only the system admin can.
    for (admin, tenant) in [(&acme_admin, "acme"), (&globex_admin, "acme")] {
        let r = put_as(
            &c,
            admin,
            &format!("/_admin/tenants/{tenant}/rate-limit"),
            &limit,
        );
        assert_eq!(
            r.status,
            403,
            "a tenant admin on a tenant limit: {}",
            r.text()
        );
    }
    c.json("PUT", "/_admin/tenants/acme/rate-limit", limit)
        .expect(204);

    // Nonsense is refused, not stored as 0.
    let r = c.json(
        "PUT",
        "/_admin/buckets/acme-data/rate-limit",
        json!({ "rps": -1 }),
    );
    assert_eq!(r.status, 400, "{}", r.text());
}
