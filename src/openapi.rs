//! The OpenAPI 3.1 document served at `/openapi.json`.
//!
//! The document is a static asset so it can be validated independently; it is
//! parsed once on first use.

use std::sync::OnceLock;

use serde_json::Value;

static DOCUMENT: OnceLock<Value> = OnceLock::new();

pub fn document() -> &'static Value {
    DOCUMENT.get_or_init(
        || match serde_json::from_str::<Value>(include_str!("openapi.json")) {
            Ok(document) => document,
            Err(err) => {
                tracing::error!(%err, "parse bundled openapi.json");
                serde_json::json!({
                    "openapi": "3.1.0",
                    "info": { "title": "ego-bridge API", "version": "1.0.0" },
                    "paths": {}
                })
            }
        },
    )
}
