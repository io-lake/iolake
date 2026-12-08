//! A request is authorized as what it does.
//!
//! Authorization reads the raw query to tell `PUT /b?policy` from `PUT /b`;
//! the handler reads it through an extractor that decodes it. A sub-resource
//! spelled `?%70olicy` was therefore a bucket creation to one (allowed to any
//! signed-in user) and a policy write to the other: a user with no rights on
//! a bucket could set its lifecycle, versioning, policy and the rest. A query
//! parameter name written with an escape is now refused before anything reads
//! it.

use iolake_e2e::Cluster;
use serde_json::json;

/// A plain user of `tenant` (no admin, no policy): its `(access_key, secret_key)`.
fn user(c: &Cluster, tenant: &str, name: &str) -> (String, String) {
    let u = c.json(
        "POST",
        "/_admin/users",
        json!({"display_name": name, "tenant": tenant}),
    );
    u.expect_ok();
    let id = u.json()["user_id"].as_str().unwrap().to_string();
    let k = c.json(
        "POST",
        &format!("/_admin/users/{id}/access-keys"),
        json!({}),
    );
    k.expect_ok();
    let k = k.json();
    (
        k["access_key_id"].as_str().unwrap().to_string(),
        k["secret_access_key"].as_str().unwrap().to_string(),
    )
}

/// `name` with its first letter percent-encoded: `policy` → `%70olicy`.
fn escaped(name: &str) -> String {
    format!("%{:02x}{}", name.as_bytes()[0], &name[1..])
}

const LIFECYCLE: &[u8] = b"<LifecycleConfiguration><Rule><ID>wipe</ID><Status>Enabled</Status>\
    <Filter><Prefix></Prefix></Filter><Expiration><Days>1</Days></Expiration></Rule>\
    </LifecycleConfiguration>";
const VERSIONING: &[u8] =
    b"<VersioningConfiguration><Status>Enabled</Status></VersioningConfiguration>";

#[test]
#[allow(clippy::too_many_lines)] // one cluster: every sub-resource, then what is left unchanged
fn an_escaped_sub_resource_name_is_refused_not_run_as_something_else() {
    let c = Cluster::start();
    c.json(
        "POST",
        "/_admin/tenants",
        json!({"name": "acme", "display_name": "acme", "enabled": true}),
    )
    .expect_ok();
    let alice = user(&c, "acme", "alice");
    let bob = user(&c, "acme", "bob");
    c.request_as("PUT", "/alice-data", b"", &alice.0, &alice.1)
        .expect_ok();
    c.request_as("PUT", "/alice-data/k", b"x", &alice.0, &alice.1)
        .expect_ok();

    // Spelled plainly, Bob is refused: he has no rights on Alice's bucket.
    for (name, body) in [("lifecycle", LIFECYCLE), ("versioning", VERSIONING)] {
        let r = c.request_as("PUT", &format!("/alice-data?{name}"), body, &bob.0, &bob.1);
        assert_eq!(r.status, 403, "bob PUT ?{name}: {}", r.text());
    }

    // Spelled with an escape, the request is refused whoever sends it, for
    // every sub-resource and method, on a bucket and on an object.
    let bucket_subresources = [
        "policy",
        "lifecycle",
        "versioning",
        "object-lock",
        "encryption",
        "acl",
        "ownershipControls",
        "publicAccessBlock",
        "cors",
        "tagging",
        "replication",
        "logging",
    ];
    for name in bucket_subresources {
        for (method, body) in [("PUT", VERSIONING), ("DELETE", &b""[..]), ("GET", &b""[..])] {
            for (ak, sk) in [&bob, &alice] {
                let r = c.request_as_with_wire_query(
                    method,
                    &format!("/alice-data?{name}="),
                    &format!("{}=", escaped(name)),
                    body,
                    ak,
                    sk,
                );
                assert_eq!(r.status, 400, "{method} ?{}: {}", escaped(name), r.text());
                assert!(
                    r.text().contains("<Code>InvalidArgument</Code>"),
                    "{}",
                    r.text()
                );
            }
        }
    }
    for (method, name) in [
        ("PUT", "tagging"),
        ("PUT", "acl"),
        ("PUT", "retention"),
        ("PUT", "legal-hold"),
        ("POST", "uploads"),
        ("POST", "restore"),
        ("DELETE", "tagging"),
        ("DELETE", "versionId"),
        ("GET", "versionId"),
    ] {
        let r = c.request_as_with_wire_query(
            method,
            &format!("/alice-data/k?{name}="),
            &format!("{}=", escaped(name)),
            b"",
            &bob.0,
            &bob.1,
        );
        assert_eq!(r.status, 400, "{method} /k?{}: {}", escaped(name), r.text());
    }
    // `+` is an escape too (a space, to the handler's decoder).
    let r = c.request_as_with_wire_query("PUT", "/alice-data?a%20b=", "a+b=", b"", &bob.0, &bob.1);
    assert_eq!(r.status, 400, "{}", r.text());

    // Nothing of Alice's changed, and her object is still hers alone.
    c.request_as("GET", "/alice-data?lifecycle", b"", &alice.0, &alice.1)
        .expect(404);
    c.request_as("GET", "/alice-data?policy", b"", &alice.0, &alice.1)
        .expect(404);
    let v = c.request_as("GET", "/alice-data?versioning", b"", &alice.0, &alice.1);
    assert!(
        !v.text().contains("<Status>"),
        "versioning untouched: {}",
        v.text()
    );
    c.request_as("GET", "/alice-data/k", b"", &alice.0, &alice.1)
        .expect(200);
    c.request_as("GET", "/alice-data/k", b"", &bob.0, &bob.1)
        .expect(403);

    // Escapes in a *value* are ordinary, and plain names work as before.
    c.request_as(
        "GET",
        "/alice-data?list-type=2&prefix=a%2Fb",
        b"",
        &alice.0,
        &alice.1,
    )
    .expect(200);
    c.request_as(
        "PUT",
        "/alice-data?versioning",
        VERSIONING,
        &alice.0,
        &alice.1,
    )
    .expect(200);
}

/// Authorization and the handlers each pick the operation from the
/// sub-resource, in their own order: `POST /k?uploadId=X&select` was
/// authorized as a read and completed a multipart upload. A request naming two
/// sub-resources is refused, so there is no order to disagree about.
#[test]
fn a_request_naming_two_sub_resources_is_refused() {
    let c = Cluster::start();
    c.request("PUT", "/two", b"").expect_ok();
    c.request("PUT", "/two/k", b"x").expect_ok();

    for (method, path) in [
        ("POST", "/two/k?uploadId=abc&select&select-type=2"),
        ("POST", "/two/k?select&select-type=2&uploadId=abc"),
        ("POST", "/two/k?uploads&grep"),
        ("PUT", "/two/k?uploadId=abc&partNumber=1&acl"),
        ("PUT", "/two/k?tagging&retention"),
        ("GET", "/two/k?uploadId=abc&tagging"),
        ("DELETE", "/two/k?tagging&uploadId=abc"),
        ("PUT", "/two?policy&tagging"),
        ("PUT", "/two?lifecycle&versioning"),
        ("GET", "/two?policy&versions"),
        ("DELETE", "/two?policy&lifecycle"),
        ("POST", "/two?delete&grep"),
    ] {
        let r = c.request(method, path, b"");
        assert_eq!(r.status, 400, "{method} {path}: {}", r.text());
        assert!(
            r.text().contains("<Code>InvalidRequest</Code>"),
            "{method} {path}: {}",
            r.text()
        );
    }

    // One sub-resource with the parameters that qualify it is an ordinary
    // request, and so is the same sub-resource named twice.
    c.request("GET", "/two?versions&prefix=k&max-keys=5", b"")
        .expect(200);
    c.request("GET", "/two?uploads&max-uploads=5", b"")
        .expect(200);
    c.request("GET", "/two/k?tagging&versionId=null", b"")
        .expect(200);
    c.request("GET", "/two?list-type=2&prefix=k", b"")
        .expect(200);
    c.request("GET", "/two/k", b"").expect(200);
}
