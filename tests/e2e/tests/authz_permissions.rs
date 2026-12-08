//! Permissions that were named and never asked for, and answers a browser
//! could run.
//!
//! - Overriding a GOVERNANCE lock (`x-amz-bypass-governance-retention`) took
//!   no permission: whoever could delete could delete what was locked.
//! - Naming a version (`?versionId`) was authorized as the plain read or
//!   delete, so `s3:GetObjectVersion` and `s3:DeleteObjectVersion` meant
//!   nothing.
//! - A prefix grep was admitted as a read of the bucket and then read every
//!   key under the prefix, a `Deny` on some of them notwithstanding.
//! - A policy conditioned on a key no request carries was stored and never
//!   held.
//! - An HTML object was served as a page of the gateway's own origin.

use iolake_e2e::Cluster;
use serde_json::{Value, json};

/// A plain user of the system tenant: `(arn, access_key, secret_key)`.
fn user(c: &Cluster, name: &str) -> (String, String, String) {
    let u = c.json("POST", "/_admin/users", json!({"display_name": name}));
    u.expect_ok();
    let u = u.json();
    let id = u["user_id"].as_str().unwrap();
    let k = c.json(
        "POST",
        &format!("/_admin/users/{id}/access-keys"),
        json!({}),
    );
    k.expect_ok();
    let k = k.json();
    (
        u["arn"].as_str().unwrap().to_string(),
        k["access_key_id"].as_str().unwrap().to_string(),
        k["secret_access_key"].as_str().unwrap().to_string(),
    )
}

/// Set `bucket`'s policy to `statements`.
fn set_policy(c: &Cluster, bucket: &str, statements: &[Value]) {
    let doc = json!({"Version": "2012-10-17", "Statement": statements}).to_string();
    c.request("PUT", &format!("/{bucket}?policy"), doc.as_bytes())
        .expect_ok();
}

fn allow(arn: &str, bucket: &str, actions: &[&str]) -> Value {
    json!({"Effect": "Allow", "Principal": {"AWS": arn}, "Action": actions,
        "Resource": format!("arn:aws:s3:::{bucket}/*")})
}

fn retention(date: &str) -> String {
    format!(
        "<Retention><Mode>GOVERNANCE</Mode><RetainUntilDate>{date}</RetainUntilDate></Retention>"
    )
}

const BYPASS: &[(&str, &str)] = &[("x-amz-bypass-governance-retention", "true")];

#[test]
fn a_locked_version_needs_its_own_permissions() {
    let c = Cluster::start();
    let bob = user(&c, "bob");
    c.request_with_headers(
        "PUT",
        "/worm",
        b"",
        &[("x-amz-bucket-object-lock-enabled", "true")],
    )
    .expect(200);
    let put = |key: &str| {
        let r = c.request("PUT", &format!("/worm/{key}"), b"worm");
        r.expect(200);
        r.header("x-amz-version-id").expect("a version")
    };
    let locked = put("locked");
    c.request(
        "PUT",
        "/worm/locked?retention",
        retention("2099-01-02T00:00:00Z").as_bytes(),
    )
    .expect(200);
    let old = put("plain");
    put("plain");

    let as_bob = |method: &str, path: &str, body: &[u8], headers: &[(&str, &str)]| {
        c.request_as_with_headers(method, path, body, &bob.1, &bob.2, headers)
    };
    let shorter = retention("2099-01-01T00:00:00Z");

    // The plain read, delete and retention rights reach no version and
    // override no lock.
    let plain = ["s3:GetObject", "s3:DeleteObject", "s3:PutObjectRetention"];
    set_policy(&c, "worm", &[allow(&bob.0, "worm", &plain)]);
    as_bob("GET", "/worm/plain", b"", &[]).expect(200);
    as_bob("GET", &format!("/worm/plain?versionId={old}"), b"", &[]).expect(403);
    as_bob("HEAD", &format!("/worm/plain?versionId={old}"), b"", &[]).expect(403);
    as_bob("DELETE", &format!("/worm/plain?versionId={old}"), b"", &[]).expect(403);
    as_bob(
        "DELETE",
        &format!("/worm/locked?versionId={locked}"),
        b"",
        BYPASS,
    )
    .expect(403);

    // With the version rights, the version is read and the unlocked one
    // deleted; the locked one stays, the bypass header notwithstanding.
    let versions = [
        "s3:GetObject",
        "s3:DeleteObject",
        "s3:PutObjectRetention",
        "s3:GetObjectVersion",
        "s3:DeleteObjectVersion",
    ];
    set_policy(&c, "worm", &[allow(&bob.0, "worm", &versions)]);
    as_bob("GET", &format!("/worm/plain?versionId={old}"), b"", &[]).expect(200);
    as_bob("DELETE", &format!("/worm/plain?versionId={old}"), b"", &[]).expect(204);
    let refused = as_bob(
        "DELETE",
        &format!("/worm/locked?versionId={locked}"),
        b"",
        BYPASS,
    );
    assert_eq!(refused.status, 403, "{}", refused.text());
    assert!(refused.text().contains("governance"), "{}", refused.text());
    as_bob("PUT", "/worm/locked?retention", shorter.as_bytes(), BYPASS).expect(403);
    c.request("GET", &format!("/worm/locked?versionId={locked}"), b"")
        .expect(200);

    // The right to override the lock is what overrides it.
    let mut bypass = versions.to_vec();
    bypass.push("s3:BypassGovernanceRetention");
    set_policy(&c, "worm", &[allow(&bob.0, "worm", &bypass)]);
    as_bob("PUT", "/worm/locked?retention", shorter.as_bytes(), BYPASS).expect(200);
    // Without the header the lock still holds for the same caller.
    as_bob(
        "DELETE",
        &format!("/worm/locked?versionId={locked}"),
        b"",
        &[],
    )
    .expect(403);
    as_bob(
        "DELETE",
        &format!("/worm/locked?versionId={locked}"),
        b"",
        BYPASS,
    )
    .expect(204);
}

#[test]
fn a_prefix_grep_reads_only_the_keys_its_caller_may() {
    let c = Cluster::start();
    let bob = user(&c, "bob");
    c.request("PUT", "/logs", b"").expect_ok();
    c.request("PUT", "/logs/public/a", b"a needle here\n")
        .expect_ok();
    c.request("PUT", "/logs/secret/b", b"the needle is secret\n")
        .expect_ok();
    set_policy(
        &c,
        "logs",
        &[
            allow(&bob.0, "logs", &["s3:GetObject"]),
            json!({"Effect": "Deny", "Principal": {"AWS": bob.0}, "Action": "s3:GetObject",
                "Resource": "arn:aws:s3:::logs/secret/*"}),
        ],
    );
    c.request_as("GET", "/logs/secret/b", b"", &bob.1, &bob.2)
        .expect(403);

    let grep = |ak: &str, sk: &str| {
        let r = c.request_as_with_headers(
            "POST",
            "/logs?grep",
            json!({"pattern": "needle"}).to_string().as_bytes(),
            ak,
            sk,
            &[("content-type", "application/json")],
        );
        r.expect(200);
        r.text()
    };
    let bobs = grep(&bob.1, &bob.2);
    assert!(bobs.contains("a needle here"), "{bobs}");
    assert!(!bobs.contains("secret"), "{bobs}");
    // The administrator's scan finds both.
    let all = grep(&c.access_key, &c.secret_key);
    assert!(
        all.contains("a needle here") && all.contains("the needle is secret"),
        "{all}"
    );
}

#[test]
fn a_policy_that_would_never_take_effect_is_not_stored() {
    let c = Cluster::start();
    c.request("PUT", "/guarded", b"").expect_ok();
    let put = |statement: Value| {
        let doc = json!({"Version": "2012-10-17", "Statement": [statement]}).to_string();
        c.request("PUT", "/guarded?policy", doc.as_bytes())
    };
    for (key, value) in [
        ("aws:Referer", "https://example.com/*"),
        ("s3:VersionId", "v1"),
    ] {
        let r = put(
            json!({"Effect": "Deny", "Principal": "*", "Action": "s3:GetObject",
            "Resource": "arn:aws:s3:::guarded/*",
            "Condition": {"StringNotLike": {key: value}}}),
        );
        assert_eq!(r.status, 400, "{key}: {}", r.text());
        assert!(r.text().contains(key), "{}", r.text());
    }
    let r = put(
        json!({"Effect": "Deny", "Principal": "*", "Action": "s3:GetObject",
        "NotAction": "s3:PutObject", "Resource": "arn:aws:s3:::guarded/*"}),
    );
    assert_eq!(r.status, 400, "{}", r.text());
    c.request("GET", "/guarded?policy", b"").expect(404);

    // A condition on a key requests do carry is stored.
    put(
        json!({"Effect": "Deny", "Principal": "*", "Action": "s3:GetObject",
        "Resource": "arn:aws:s3:::guarded/*",
        "Condition": {"Bool": {"aws:SecureTransport": "false"}}}),
    )
    .expect_ok();
}

#[test]
fn an_object_is_answered_as_content_not_as_a_page_of_the_gateway() {
    let c = Cluster::start();
    c.request("PUT", "/site", b"").expect_ok();
    c.request(
        "PUT",
        "/site/x.html",
        b"<script>fetch('/_admin/users')</script>",
    )
    .expect_ok();
    // Served as HTML (the reader may ask for any type, as the writer may
    // store any).
    let r = c.request("GET", "/site/x.html?response-content-type=text/html", b"");
    r.expect(200);
    assert_eq!(r.header("content-type").as_deref(), Some("text/html"));
    assert_eq!(
        r.header("content-security-policy").as_deref(),
        Some("sandbox")
    );
    assert_eq!(
        r.header("x-content-type-options").as_deref(),
        Some("nosniff")
    );
    // Refusals too: an error body is not a page either.
    let missing = c.request("GET", "/site/none", b"");
    assert_eq!(
        missing.header("content-security-policy").as_deref(),
        Some("sandbox")
    );
}

#[test]
fn active_content_is_an_explicit_choice() {
    let c = Cluster::start_with_args(1, &["--allow-active-content"]);
    c.request("PUT", "/site", b"").expect_ok();
    c.request("PUT", "/site/x.html", b"<p>hi</p>").expect_ok();
    let r = c.request("GET", "/site/x.html", b"");
    r.expect(200);
    assert_eq!(r.header("content-security-policy"), None);
    assert_eq!(
        r.header("x-content-type-options").as_deref(),
        Some("nosniff")
    );
}
