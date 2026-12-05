//! Attachment inspection through a loopback mailxrayd.
//!
//! The webmail never talks to mailxrayd itself: it is a loopback service with no
//! auth and no CORS, so the browser asks this backend and the backend fetches
//! the attachment from the mail server with the caller's own credentials, hands
//! the bytes to mailxrayd, and returns the report.
//!
//!   POST /api/v1/mailboxes/:mb/messages/:msg/attachments/:att/inspect
//!   GET  /api/v1/mailxray/report/:hash     cached report, for the same caller
//!
//! Reads `MAILXRAY_URL` (e.g. `http://127.0.0.1:8377`). While it is empty every
//! endpoint here answers 503 `mailxray_unavailable`, so a deployment without the
//! inspector works exactly as before.

use std::sync::OnceLock;
use std::time::Duration;

use axum::{
    Json,
    body::Bytes,
    extract::{Path, State},
    http::{StatusCode, header},
    response::IntoResponse,
};
use serde_json::Value;

use iris_config::limits::MAX_ATTACHMENT_BYTES;

use crate::{
    ApiError, ApiResult, CurrentUser, S, check_read_limit, find_attachment, mailbox_creds,
    owned_account, valid_message_id, valid_part_id,
};

/// One shared client: reports are small, but the connection to the loopback
/// daemon is reused across requests.
fn http() -> &'static reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .build()
            .expect("mailxray client")
    })
}

/// The loopback daemon's base URL, read once from `MAILXRAY_URL`. It is not a
/// secret and not per-request, so it is resolved at first use and cached.
fn base() -> Result<&'static str, ApiError> {
    static URL: OnceLock<String> = OnceLock::new();
    let url = URL.get_or_init(|| {
        std::env::var("MAILXRAY_URL")
            .map(|v| v.trim().trim_end_matches('/').to_owned())
            .unwrap_or_default()
    });
    if url.is_empty() {
        return Err(ApiError(StatusCode::SERVICE_UNAVAILABLE, "mailxray_unavailable"));
    }
    Ok(url.as_str())
}

fn daemon_error(status: StatusCode) -> ApiError {
    if status == StatusCode::NOT_FOUND {
        ApiError(StatusCode::NOT_FOUND, "not_found")
    } else {
        ApiError(StatusCode::BAD_GATEWAY, "mailxray_error")
    }
}

/// Inspect one attachment of a message the caller owns.
pub async fn inspect_attachment(
    State(s): S,
    axum::Extension(u): axum::Extension<CurrentUser>,
    Path((mailbox_id, message_id, attachment_id)): Path<(String, String, String)>,
) -> ApiResult {
    let upstream = base()?;
    let account = owned_account(&s, &u, &mailbox_id).await?;
    let creds = mailbox_creds(&u, &mailbox_id)?;
    if !valid_message_id(&message_id) || !valid_part_id(&attachment_id) {
        return Err(ApiError(StatusCode::BAD_REQUEST, "invalid_request"));
    }
    check_read_limit(&s, &u).await?;

    let m = s
        .jmap
        .get_message(&creds.user, &creds.pass, &account, &message_id)
        .await?;
    let a = find_attachment(&m, &attachment_id)
        .ok_or(ApiError(StatusCode::NOT_FOUND, "not_found"))?;
    if a.size > MAX_ATTACHMENT_BYTES {
        return Err(ApiError(StatusCode::PAYLOAD_TOO_LARGE, "too_large"));
    }

    let bytes = s
        .jmap
        .download_blob_bytes(&creds.user, &creds.pass, &account, &a.blob_id, &a.name)
        .await?;

    let resp = http()
        .post(format!("{upstream}/inspect"))
        .query(&[("name", a.name.as_str())])
        .body(bytes)
        .send()
        .await
        .map_err(|_| ApiError(StatusCode::BAD_GATEWAY, "mailxray_error"))?;

    if !resp.status().is_success() {
        return Err(daemon_error(resp.status()));
    }
    let report: Value = resp
        .json()
        .await
        .map_err(|_| ApiError(StatusCode::BAD_GATEWAY, "mailxray_error"))?;
    Ok(Json(report).into_response())
}

/// One archive member, so the card can show what is inside without handing the
/// archive to the browser. Bounded and inert classes only, decided by the daemon.
pub async fn attachment_entry(
    State(s): S,
    axum::Extension(u): axum::Extension<CurrentUser>,
    Path((mailbox_id, message_id, attachment_id)): Path<(String, String, String)>,
    axum::extract::Query(q): axum::extract::Query<EntryQuery>,
) -> ApiResult {
    let upstream = base()?;
    let account = owned_account(&s, &u, &mailbox_id).await?;
    let creds = mailbox_creds(&u, &mailbox_id)?;
    if !valid_message_id(&message_id) || !valid_part_id(&attachment_id) {
        return Err(ApiError(StatusCode::BAD_REQUEST, "invalid_request"));
    }
    check_read_limit(&s, &u).await?;

    let m = s
        .jmap
        .get_message(&creds.user, &creds.pass, &account, &message_id)
        .await?;
    let a = find_attachment(&m, &attachment_id)
        .ok_or(ApiError(StatusCode::NOT_FOUND, "not_found"))?;
    if a.size > MAX_ATTACHMENT_BYTES {
        return Err(ApiError(StatusCode::PAYLOAD_TOO_LARGE, "too_large"));
    }
    let bytes = s
        .jmap
        .download_blob_bytes(&creds.user, &creds.pass, &account, &a.blob_id, &a.name)
        .await?;

    let resp = http()
        .post(format!("{upstream}/entry"))
        .query(&[("path", q.path.as_str())])
        .body(bytes)
        .send()
        .await
        .map_err(|_| ApiError(StatusCode::BAD_GATEWAY, "mailxray_error"))?;

    let status = resp.status();
    let content_type = resp
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("application/octet-stream")
        .to_string();
    let body: Bytes = resp
        .bytes()
        .await
        .map_err(|_| ApiError(StatusCode::BAD_GATEWAY, "mailxray_error"))?;
    if !status.is_success() {
        return Err(daemon_error(status));
    }
    Ok((
        [
            (header::CONTENT_TYPE, content_type.as_str()),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
            (header::CONTENT_DISPOSITION, "inline"),
            (header::CACHE_CONTROL, "private, max-age=300"),
        ],
        body,
    )
        .into_response())
}

#[derive(serde::Deserialize)]
pub struct EntryQuery {
    pub path: String,
}

/// A cached report by content hash. The hash is only a key, so a caller still
/// needs a session, and a report is only reachable if it was produced for mail
/// this deployment saw.
pub async fn report(
    State(s): S,
    axum::Extension(_u): axum::Extension<CurrentUser>,
    Path(hash): Path<String>,
) -> ApiResult {
    let upstream = base()?;
    if hash.len() != 64 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(ApiError(StatusCode::BAD_REQUEST, "invalid_request"));
    }
    let resp = http()
        .get(format!("{upstream}/report/{hash}"))
        .send()
        .await
        .map_err(|_| ApiError(StatusCode::BAD_GATEWAY, "mailxray_error"))?;
    if !resp.status().is_success() {
        return Err(daemon_error(resp.status()));
    }
    let report: Value = resp
        .json()
        .await
        .map_err(|_| ApiError(StatusCode::BAD_GATEWAY, "mailxray_error"))?;
    Ok(Json(report).into_response())
}

/// Status for the admin dashboard: is the feature on, and does the daemon answer.
#[derive(serde::Serialize)]
pub struct Status {
    enabled: bool,
    reachable: bool,
    latency_ms: u64,
}

pub async fn status(
    State(s): S,
    axum::Extension(u): axum::Extension<CurrentUser>,
) -> ApiResult {
    crate::admin::require_admin(&s.config, &u.email)?;
    let Ok(base) = base() else {
        return Ok(Json(Status { enabled: false, reachable: false, latency_ms: 0 }).into_response());
    };
    let started = std::time::Instant::now();
    let reachable = http()
        .get(format!("{base}/health"))
        .timeout(Duration::from_secs(3))
        .send()
        .await
        .map(|r| r.status().is_success())
        .unwrap_or(false);
    Ok(Json(Status {
        enabled: true,
        reachable,
        latency_ms: started.elapsed().as_millis() as u64,
    })
    .into_response())
}

/// Refusals that concerned this user, newest first. The daemon keeps only names,
/// codes and envelope, so this can say what happened without any payload.
pub async fn blocked(
    State(_s): S,
    axum::Extension(u): axum::Extension<CurrentUser>,
) -> ApiResult {
    let Ok(base) = base() else {
        return Ok(Json(serde_json::json!({ "blocked": [] })).into_response());
    };
    let resp = http()
        .get(format!("{base}/blocked?limit=200"))
        .send()
        .await
        .map_err(|_| ApiError(StatusCode::BAD_GATEWAY, "mailxray_error"))?;
    let body: Value = resp
        .json()
        .await
        .map_err(|_| ApiError(StatusCode::BAD_GATEWAY, "mailxray_error"))?;
    let me = u.email.to_lowercase();
    let mine: Vec<Value> = body
        .get("blocked")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .filter(|e| {
            e.get("to")
                .and_then(|t| t.as_array())
                .map(|a| {
                    a.iter().any(|x| {
                        x.as_str()
                            .map(|s| s.eq_ignore_ascii_case(&me))
                            .unwrap_or(false)
                    })
                })
                .unwrap_or(false)
        })
        .collect();
    Ok(Json(serde_json::json!({ "blocked": mine })).into_response())
}
