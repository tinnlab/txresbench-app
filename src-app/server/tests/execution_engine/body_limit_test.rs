//! bug-run-request-size — the run request body limit (the 413 `RUN_TOO_LARGE`
//! surface) over the REAL spawned server and a REAL socket.
//!
//! The run create + marker-ranking requests carry the PARSED TABLES (the
//! measurements table dominates — ~35 bytes per long row), so axum's 2 MiB
//! default refused a file the validator accepts. The fix raises that to
//! `runs.max_body_bytes` (256 MiB default; lowered HERE to 1 MiB through the
//! app's OWN config — the test seam the lead decided: a test sends ~1-3 MB,
//! not 256 MB) and, over the limit, answers 413 `RUN_TOO_LARGE` while reading
//! + discarding the rest of the body (up to 4x the limit) so the still-writing
//! client receives the answer instead of a broken pipe / connection reset.
//!
//! Every test here asserts the CLIENT actually READ the response (status +
//! JSON body) — the broken-pipe symptom was the client never seeing the 413.

use serde_json::{json, Value};

use super::{cohort_patients_table, owner_token};
use crate::common::{TestOptions, TestServer};

/// The lowered limit every "over/under" test runs with (the app config
/// `runs.max_body_bytes`; the production default stays 256 MiB — see the
/// default-limit test below). 1 MiB: ~1-3 MiB bodies, all within the 4x
/// drain bound (4 MiB), so the drain can complete before the answer.
const LOWERED_LIMIT: usize = 1024 * 1024;

/// Spawn a server whose `runs.max_body_bytes` is 1 MiB.
async fn lowered_server() -> TestServer {
    TestServer::spawn_with(TestOptions {
        extra_config_yaml: Some(format!("runs:\n  max_body_bytes: {LOWERED_LIMIT}\n")),
        ..Default::default()
    })
    .await
}

/// A JSON body of EXACTLY the shape the limit test needs: a top-level
/// `pad` string of `target_bytes - overhead` chars (the overhead keeps the
/// body total at `target_bytes`). Only used for OVER-limit rejections (the
/// 413 is answered before the schema is read) and for the just-under cases
/// where a later validation error is fine.
fn padded_body(target_bytes: usize) -> Vec<u8> {
    let pad = target_bytes.saturating_sub(32);
    serde_json::to_vec(&json!({ "pad": "x".repeat(pad) })).unwrap()
}

/// The cohort run-create body, padded to `target_bytes` by a giant (never
/// matched) method id — the body stage is what is exercised; the run then
/// refuses the unknown method (404), i.e. a later validation error.
fn padded_run_body(target_bytes: usize) -> Value {
    let mut body = super::cohort_run_body(&["cox-cutpoint-risk"], 1, false);
    let base = serde_json::to_vec(&body).unwrap().len();
    let pad = target_bytes.saturating_sub(base).max(1);
    body["method_ids"][0] = Value::String("x".repeat(pad));
    body
}

/// The cohort marker-ranking body, padded to `target_bytes` inside the
/// patients table's LAST id cell (a string field; the ranking's later
/// validation either accepts or refuses — the body stage is what is proved).
fn padded_ranking_body(target_bytes: usize) -> Value {
    let mut body = json!({
        "patients": cohort_patients_table(),
        "measurements": super::cohort_measurements_table(),
        "joins": [],
        "mapping": [],
        "keep_copies": true,
        "endpoint": "pfs",
        "decision_day": 56.0,
    });
    let base = serde_json::to_vec(&body).unwrap().len();
    let pad = target_bytes.saturating_sub(base).max(1);
    let rows = body["patients"]["rows"].as_array_mut().expect("patients rows");
    let last = rows.last_mut().expect("cohort has rows");
    last[0] = Value::String("x".repeat(pad));
    body
}

#[tokio::test]
async fn run_create_just_under_the_lowered_limit_is_not_413() {
    let server = lowered_server().await;
    let token = owner_token(&server).await;
    // ~900 KB of the 1 MiB limit: the body stage accepts it, the run then
    // refuses the padded method id (404 METHOD_NOT_FOUND — a LATER
    // validation error, deliberately not the body limit).
    let body = padded_run_body(900_000);
    let resp = server
        .client
        .post(server.api_url("/txr/runs"))
        .bearer_auth(&token)
        .header("content-type", "application/json")
        .body(serde_json::to_vec(&body).unwrap())
        .send()
        .await
        .expect("under-limit run create");
    let status = resp.status().as_u16();
    assert_ne!(status, 413, "a body just under the limit is not 413");
    // The later validation error is the 404 from the unknown (padded) method
    // — the response is READ and parsed by the client.
    let val: Value = resp.json().await.expect("error body parses");
    assert_eq!(super::error_code(&val), "METHOD_NOT_FOUND", "body: {val}");
}

#[tokio::test]
async fn marker_ranking_just_under_the_lowered_limit_is_not_413() {
    let server = lowered_server().await;
    let token = owner_token(&server).await;
    let body = padded_ranking_body(900_000);
    let resp = server
        .client
        .post(server.api_url("/txr/runs/marker-ranking"))
        .bearer_auth(&token)
        .header("content-type", "application/json")
        .body(serde_json::to_vec(&body).unwrap())
        .send()
        .await
        .expect("under-limit marker ranking");
    let status = resp.status().as_u16();
    assert_ne!(status, 413, "a body just under the limit is not 413");
    // The client reads the answer (whatever the ranking later says).
    let _: Value = resp.json().await.expect("answer body parses");
}

#[tokio::test]
async fn run_create_over_the_limit_answers_413_run_too_large_no_reset() {
    let server = lowered_server().await;
    let token = owner_token(&server).await;
    // ~1.2 MiB over the 1 MiB limit, WITH Content-Length: the server refuses
    // before parsing, reads + discards the body (within the 4x drain bound),
    // and the CLIENT receives the 413 — a broken pipe / reset is exactly the
    // symptom this test fails on.
    let body = padded_body(1_200_000);
    let resp = server
        .client
        .post(server.api_url("/txr/runs"))
        .bearer_auth(&token)
        .header("content-type", "application/json")
        .body(body)
        .send()
        .await
        .expect("the client must not hit a broken pipe / reset");
    assert_eq!(resp.status().as_u16(), 413, "over the limit -> 413");
    let val: Value = resp.json().await.expect("the 413 body is read by the client");
    assert_eq!(val["error_code"], "RUN_TOO_LARGE", "body: {val}");
    let message = val["error"].as_str().expect("a message");
    assert!(
        message.contains("over 1 MB") && message.starts_with("The run is too large to start"),
        "message: {message}"
    );
}

#[tokio::test]
async fn marker_ranking_over_the_limit_answers_413_run_too_large_no_reset() {
    let server = lowered_server().await;
    let token = owner_token(&server).await;
    let body = padded_body(1_200_000);
    let resp = server
        .client
        .post(server.api_url("/txr/runs/marker-ranking"))
        .bearer_auth(&token)
        .header("content-type", "application/json")
        .body(body)
        .send()
        .await
        .expect("the client must not hit a broken pipe / reset");
    assert_eq!(resp.status().as_u16(), 413, "over the limit -> 413");
    let val: Value = resp.json().await.expect("the 413 body is read by the client");
    assert_eq!(val["error_code"], "RUN_TOO_LARGE", "body: {val}");
}

#[tokio::test]
async fn a_body_without_content_length_that_grows_over_the_limit_gets_the_413() {
    let server = lowered_server().await;
    let token = owner_token(&server).await;
    // NO Content-Length: a chunked stream (128 KiB chunks, ~1.2 MiB total).
    // The server reads until the limit, keeps discarding (the drain bound
    // covers it), and answers the SAME 413 — the client reads it. This is the
    // second arm of the broken-pipe fix (a body the server cannot size up
    // front).
    let chunk = bytes::Bytes::from(vec![b'x'; 128 * 1024]);
    let chunks: Vec<reqwest::Result<bytes::Bytes>> = (0..10)
        .map(|_| Ok(chunk.clone()))
        .collect();
    let stream = reqwest::Body::wrap_stream(futures_util::stream::iter(chunks));
    let resp = server
        .client
        .post(server.api_url("/txr/runs"))
        .bearer_auth(&token)
        .header("content-type", "application/json")
        .body(stream)
        .send()
        .await
        .expect("the client must not hit a broken pipe / reset");
    assert_eq!(resp.status().as_u16(), 413, "a growing body -> 413");
    let val: Value = resp.json().await.expect("the 413 body is read by the client");
    assert_eq!(val["error_code"], "RUN_TOO_LARGE", "body: {val}");
}

#[tokio::test]
async fn a_3mb_body_with_294_markers_passes_the_default_limit() {
    // The plan's archived symptom: a ~2-3 MB run body was a 413 under axum's
    // 2 MiB default. With the DEFAULT limit (256 MiB — no `runs:` block) the
    // same shape must pass the BODY stage; whatever the engine later says
    // (202, or a validation refusal) is never the body limit.
    let server = TestServer::spawn().await;
    let token = owner_token(&server).await;

    // 30 patients x 10 draws x 294 markers = 88,200 long rows (~3 MiB).
    let mut measure_rows: Vec<Vec<String>> = Vec::new();
    for p in 1..=30 {
        let pid = format!("P{p:02}");
        for day in ["0", "28", "56", "84", "112", "168", "224", "280", "336", "392"] {
            for m in 0..294 {
                measure_rows.push(vec![
                    pid.clone(),
                    day.to_string(),
                    format!("m{m:03}"),
                    "1.5".to_string(),
                    "U/L".to_string(),
                ]);
            }
        }
    }
    let measurements = super::table_strings(
        "values.csv",
        &["patient_id", "day", "marker", "value", "unit"],
        measure_rows,
    );
    let body = json!({
        "mode": "train",
        "input": {
            "patients": cohort_patients_table(),
            "measurements": measurements,
            "predict_measurements": null,
            "joins": [],
            "mapping": [],
            "keep_copies": false,
        },
        "config": {
            "endpoint": "pfs",
            "decision_day": 56.0,
            "look_ahead_day": 238.0,
            "covariates": false,
            "at_a_time": 1,
            "cpus": null,
            "save_models": false,
            "label_day": null,
        },
        "method_ids": ["cox-cutpoint-risk"],
        "model_ids": [],
    });
    let wire = serde_json::to_vec(&body).unwrap();
    assert!(
        wire.len() > 2 * 1024 * 1024,
        "the fixture must actually cross the OLD 2 MiB default ({} bytes)",
        wire.len()
    );
    let resp = server
        .client
        .post(server.api_url("/txr/runs"))
        .bearer_auth(&token)
        .header("content-type", "application/json")
        .body(wire)
        .send()
        .await
        .expect("default-limit run create");
    let status = resp.status().as_u16();
    assert_ne!(status, 413, "a 3 MB body is accepted past the body stage");
    println!("default-limit create answered {status} (accepted past the body stage)");
    let _ = resp.json().await.unwrap_or(Value::Null);
}
