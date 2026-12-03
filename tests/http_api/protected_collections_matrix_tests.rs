//! The three tiers of protected collections (docs/internals/security.md),
//! by every path that takes a collection name from the caller (card #1184).
//!
//! The names come from `storage::protected` itself, so a collection added to
//! a tier is checked here without anyone writing a test for it. Each is
//! read and written, by an editor and by an admin, through the document API,
//! SDBQL, import and truncate, and each answer must be what its tier allows:
//! credentials are neither read nor written, what the server executes is
//! read but never written, and `_jobs` is written by an admin only.

use axum::body::Body;
use axum::http::{Request, StatusCode};
use solidb::scripting::ScriptStats;
use solidb::server::routes::create_router;
use solidb::storage::protected::{
    ADMIN_WRITE_COLLECTIONS, PROTECTED_COLLECTIONS, WRITE_PROTECTED_COLLECTIONS,
};
use solidb::storage::StorageEngine;
use std::sync::Arc;
use tempfile::TempDir;
use tower::ServiceExt;

#[derive(Clone, Copy, Debug, PartialEq)]
enum Access {
    Read,
    Write,
}

/// Each way a caller names a collection: method, URI, content type, body.
fn paths(name: &str) -> Vec<(Access, &'static str, String, &'static str, String)> {
    let db = "/_api/database/_system";
    let json = "application/json";
    vec![
        (
            Access::Read,
            "GET",
            format!("{db}/document/{name}/k"),
            json,
            String::new(),
        ),
        (
            Access::Read,
            "POST",
            format!("{db}/cursor"),
            json,
            format!(r#"{{"query":"FOR d IN {name} RETURN d"}}"#),
        ),
        (
            Access::Write,
            "POST",
            format!("{db}/document/{name}"),
            json,
            r#"{"_key":"k","x":1}"#.to_string(),
        ),
        (
            Access::Write,
            "PUT",
            format!("{db}/document/{name}/k"),
            json,
            r#"{"x":2}"#.to_string(),
        ),
        (
            Access::Write,
            "DELETE",
            format!("{db}/document/{name}/k"),
            json,
            String::new(),
        ),
        (
            Access::Write,
            "POST",
            format!("{db}/cursor"),
            json,
            format!(r#"{{"query":"INSERT {{x: 1}} INTO {name}"}}"#),
        ),
        (
            Access::Write,
            "POST",
            format!("{db}/collection/{name}/import"),
            "multipart/form-data; boundary=XBOUNDARY",
            "--XBOUNDARY--\r\n".to_string(),
        ),
        (
            Access::Write,
            "PUT",
            format!("{db}/collection/{name}/truncate"),
            json,
            String::new(),
        ),
    ]
}

#[tokio::test]
async fn each_tier_of_protected_collections_holds_on_every_path() {
    let tmp = TempDir::new().unwrap();
    let engine = StorageEngine::new(tmp.path().to_str().unwrap()).unwrap();
    engine.initialize().unwrap();
    let app = create_router(
        engine.clone(),
        None,
        None,
        None,
        None,
        Arc::new(ScriptStats::default()),
        None,
        None,
        0,
    );
    let editor = crate::common::seed_user_token(&engine, "ed", &["editor"]);
    let admin = crate::common::seed_user_token(&engine, "ad", &["admin"]);

    let mut wrong = Vec::new();
    let tiers: [(&[&str], bool, bool, bool); 3] = [
        // (names, readable, writable by an editor, writable by an admin)
        (&PROTECTED_COLLECTIONS, false, false, false),
        (&WRITE_PROTECTED_COLLECTIONS, true, false, false),
        (&ADMIN_WRITE_COLLECTIONS, true, false, true),
    ];
    for (names, readable, editor_writes, admin_writes) in tiers {
        for name in names.iter() {
            for (who, token, writes) in [
                ("editor", &editor, editor_writes),
                ("admin", &admin, admin_writes),
            ] {
                for (access, method, uri, content_type, body) in paths(name) {
                    let request = Request::builder()
                        .method(method)
                        .uri(&uri)
                        .header("Authorization", format!("Bearer {token}"))
                        .header("Content-Type", content_type)
                        .body(Body::from(body.clone()))
                        .unwrap();
                    let response = app.clone().oneshot(request).await.unwrap();
                    let status = response.status();
                    let text = axum::body::to_bytes(response.into_body(), 1 << 16)
                        .await
                        .unwrap();
                    let text = String::from_utf8_lossy(&text);
                    // Refused as protected: a 403 that names the collection,
                    // or the older guard of `_admins` and `_api_keys` on
                    // delete and truncate (400 "… protected … collection:
                    // _admins").
                    let refused = (status == StatusCode::FORBIDDEN
                        && text.contains(&format!("'{name}'")))
                        || (status == StatusCode::BAD_REQUEST
                            && text.contains("protected")
                            && text.contains(&format!("collection: {name}")));
                    // Truncate needs Admin whatever the collection: an
                    // editor's 403 there says nothing about the tier.
                    if who == "editor" && uri.ends_with("/truncate") {
                        if status != StatusCode::FORBIDDEN {
                            wrong.push(format!("{who} {method} {uri}: {status}, not refused"));
                        }
                        continue;
                    }
                    let allowed = match access {
                        Access::Read => readable,
                        Access::Write => writes,
                    };
                    if allowed == refused {
                        wrong.push(format!(
                            "{who} {method} {uri} ({access:?}): {status} {}, the tier {}",
                            text.chars().take(120).collect::<String>(),
                            if allowed { "allows it" } else { "forbids it" }
                        ));
                    }
                }
            }
        }
    }
    assert!(
        wrong.is_empty(),
        "{} answer(s):\n{}",
        wrong.len(),
        wrong.join("\n")
    );
}
