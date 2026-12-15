//! Webhook handlers for GitHub and GitLab events.

use axum::{body::Bytes, extract::State, http::HeaderMap, routing::post, Json, Router};
use hmac::{Hmac, Mac};
use serde::Deserialize;
use sha2::Sha256;
use subtle::ConstantTimeEq;

use crate::error::{ApiError, ApiResult};
use crate::state::AppState;

type HmacSha256 = Hmac<Sha256>;

/// Verify a GitHub `X-Hub-Signature-256` header against the raw request body.
fn verify_github_signature(
    secret: Option<&str>,
    headers: &HeaderMap,
    body: &[u8],
) -> ApiResult<()> {
    let Some(secret) = secret else {
        tracing::warn!(
            "Rejecting GitHub webhook: GITHUB_WEBHOOK_SECRET is not configured. \
            Set it to the secret configured on the GitHub webhook to accept events."
        );
        return Err(ApiError::Unauthorized(
            "GitHub webhooks are not configured".to_string(),
        ));
    };

    let signature = headers
        .get("X-Hub-Signature-256")
        .and_then(|v| v.to_str().ok())
        .ok_or_else(|| ApiError::Unauthorized("Missing webhook signature".to_string()))?;

    let expected = signature
        .strip_prefix("sha256=")
        .and_then(|hex_sig| hex::decode(hex_sig).ok())
        .ok_or_else(|| ApiError::Unauthorized("Invalid webhook signature".to_string()))?;

    let mut mac = HmacSha256::new_from_slice(secret.as_bytes())
        .map_err(|_| ApiError::Internal("Invalid webhook secret".to_string()))?;
    mac.update(body);
    // `verify_slice` performs a constant-time comparison.
    mac.verify_slice(&expected)
        .map_err(|_| ApiError::Unauthorized("Invalid webhook signature".to_string()))
}

/// Verify a GitLab `X-Gitlab-Token` header against the configured secret.
fn verify_gitlab_token(secret: Option<&str>, headers: &HeaderMap) -> ApiResult<()> {
    let Some(secret) = secret else {
        tracing::warn!(
            "Rejecting GitLab webhook: GITLAB_WEBHOOK_SECRET is not configured. \
            Set it to the secret token configured on the GitLab webhook to accept events."
        );
        return Err(ApiError::Unauthorized(
            "GitLab webhooks are not configured".to_string(),
        ));
    };

    let token = headers
        .get("X-Gitlab-Token")
        .map(|v| v.as_bytes())
        .ok_or_else(|| ApiError::Unauthorized("Missing webhook token".to_string()))?;

    if bool::from(token.ct_eq(secret.as_bytes())) {
        Ok(())
    } else {
        Err(ApiError::Unauthorized("Invalid webhook token".to_string()))
    }
}

fn parse_payload<T: serde::de::DeserializeOwned>(body: &[u8]) -> ApiResult<T> {
    serde_json::from_slice(body)
        .map_err(|e| ApiError::BadRequest(format!("Invalid webhook payload: {}", e)))
}

/// GitHub webhook payload.
#[derive(Debug, Deserialize)]
pub struct GitHubWebhook {
    action: Option<String>,
    pull_request: Option<GitHubPullRequest>,
    repository: Option<GitHubRepository>,
}

#[derive(Debug, Deserialize)]
pub struct GitHubPullRequest {
    number: u64,
    title: String,
    state: String,
    html_url: String,
    head: GitHubRef,
    base: GitHubRef,
    merged: Option<bool>,
    draft: Option<bool>,
}

#[derive(Debug, Deserialize)]
pub struct GitHubRef {
    #[serde(rename = "ref")]
    ref_name: String,
    sha: String,
}

#[derive(Debug, Deserialize)]
#[allow(dead_code)] // Fields read by serde
pub struct GitHubRepository {
    full_name: String,
    default_branch: String,
}

/// GitLab webhook payload.
#[derive(Debug, Deserialize)]
pub struct GitLabWebhook {
    object_kind: String,
    object_attributes: Option<GitLabMergeRequest>,
    project: Option<GitLabProject>,
}

#[derive(Debug, Deserialize)]
pub struct GitLabMergeRequest {
    iid: u64,
    title: String,
    state: String,
    url: String,
    source_branch: String,
    target_branch: String,
    last_commit: Option<GitLabCommit>,
}

#[derive(Debug, Deserialize)]
pub struct GitLabCommit {
    id: String,
}

#[derive(Debug, Deserialize)]
#[allow(dead_code)] // Fields read by serde
pub struct GitLabProject {
    path_with_namespace: String,
    default_branch: String,
}

/// Handle GitHub webhook.
async fn github_webhook(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult<Json<serde_json::Value>> {
    verify_github_signature(
        state.config().webhooks.github_secret.as_deref(),
        &headers,
        &body,
    )?;
    let payload: GitHubWebhook = parse_payload(&body)?;

    let event = headers
        .get("X-GitHub-Event")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("unknown");

    tracing::info!("Received GitHub webhook: {}", event);

    match event {
        "pull_request" => {
            if let (Some(pr), Some(repo)) = (payload.pull_request, payload.repository) {
                handle_github_pr_event(&state, &pr, &repo, payload.action.as_deref()).await?;
            }
        }
        "push" => {
            // Handle push events for branch updates
            tracing::debug!("GitHub push event received");
        }
        _ => {
            tracing::debug!("Ignoring GitHub event: {}", event);
        }
    }

    Ok(Json(serde_json::json!({ "success": true })))
}

/// Handle GitHub pull request events.
async fn handle_github_pr_event(
    state: &AppState,
    pr: &GitHubPullRequest,
    repo: &GitHubRepository,
    action: Option<&str>,
) -> ApiResult<()> {
    tracing::info!(
        "GitHub PR #{} {} on {}: {}",
        pr.number,
        action.unwrap_or("unknown"),
        repo.full_name,
        pr.title
    );

    // Find the repository in our database
    let parts: Vec<&str> = repo.full_name.split('/').collect();
    if parts.len() != 2 {
        return Ok(());
    }

    let db_repo = state
        .db()
        .repositories()
        .get_by_provider("github", parts[0], parts[1])
        .await?;

    let Some(db_repo) = db_repo else {
        tracing::debug!("Repository {} not found in database", repo.full_name);
        return Ok(());
    };

    // Find or create the branch
    let branch = state
        .db()
        .branches()
        .find_or_create(db_repo.id, &pr.head.ref_name, Some(&pr.base.ref_name))
        .await?;

    // Update branch head SHA
    state
        .db()
        .branches()
        .update_head(branch.id, &pr.head.sha)
        .await?;

    // Update or create merge request
    let mr_state = if pr.merged.unwrap_or(false) {
        stkd_db::MergeRequestState::Merged
    } else if pr.draft.unwrap_or(false) {
        stkd_db::MergeRequestState::Draft
    } else if pr.state == "closed" {
        stkd_db::MergeRequestState::Closed
    } else {
        stkd_db::MergeRequestState::Open
    };

    let mr = state
        .db()
        .merge_requests()
        .find_or_create_by_number(
            db_repo.id,
            branch.id,
            pr.number,
            &pr.title,
            &pr.html_url,
            &pr.head.ref_name,
            &pr.base.ref_name,
            &pr.number.to_string(),
        )
        .await?;

    // Update MR state
    state
        .db()
        .merge_requests()
        .update_state(mr.id, mr_state)
        .await?;

    // Update branch status and MR reference
    let branch_status = match mr_state {
        stkd_db::MergeRequestState::Merged => stkd_db::BranchStatus::Merged,
        stkd_db::MergeRequestState::Closed => stkd_db::BranchStatus::Closed,
        _ => stkd_db::BranchStatus::Active,
    };
    state
        .db()
        .branches()
        .update_status(branch.id, branch_status)
        .await?;
    state.db().branches().set_mr(branch.id, Some(mr.id)).await?;

    Ok(())
}

/// Handle GitLab webhook.
async fn gitlab_webhook(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult<Json<serde_json::Value>> {
    verify_gitlab_token(state.config().webhooks.gitlab_secret.as_deref(), &headers)?;
    let payload: GitLabWebhook = parse_payload(&body)?;

    tracing::info!("Received GitLab webhook: {}", payload.object_kind);

    match payload.object_kind.as_str() {
        "merge_request" => {
            if let (Some(mr), Some(project)) = (payload.object_attributes, payload.project) {
                handle_gitlab_mr_event(&state, &mr, &project).await?;
            }
        }
        "push" => {
            tracing::debug!("GitLab push event received");
        }
        _ => {
            tracing::debug!("Ignoring GitLab event: {}", payload.object_kind);
        }
    }

    Ok(Json(serde_json::json!({ "success": true })))
}

/// Handle GitLab merge request events.
async fn handle_gitlab_mr_event(
    state: &AppState,
    mr: &GitLabMergeRequest,
    project: &GitLabProject,
) -> ApiResult<()> {
    tracing::info!(
        "GitLab MR !{} on {}: {}",
        mr.iid,
        project.path_with_namespace,
        mr.title
    );

    // Find the repository in our database
    let parts: Vec<&str> = project.path_with_namespace.split('/').collect();
    if parts.len() < 2 {
        return Ok(());
    }

    let db_repo = state
        .db()
        .repositories()
        .get_by_provider("gitlab", parts[0], parts[parts.len() - 1])
        .await?;

    let Some(db_repo) = db_repo else {
        tracing::debug!(
            "Repository {} not found in database",
            project.path_with_namespace
        );
        return Ok(());
    };

    // Find or create the branch
    let branch = state
        .db()
        .branches()
        .find_or_create(db_repo.id, &mr.source_branch, Some(&mr.target_branch))
        .await?;

    // Update branch head SHA if available
    if let Some(commit) = &mr.last_commit {
        state
            .db()
            .branches()
            .update_head(branch.id, &commit.id)
            .await?;
    }

    // Determine MR state
    let mr_state = match mr.state.as_str() {
        "merged" => stkd_db::MergeRequestState::Merged,
        "closed" => stkd_db::MergeRequestState::Closed,
        _ => stkd_db::MergeRequestState::Open,
    };

    // Find or create merge request
    let db_mr = state
        .db()
        .merge_requests()
        .find_or_create_by_number(
            db_repo.id,
            branch.id,
            mr.iid,
            &mr.title,
            &mr.url,
            &mr.source_branch,
            &mr.target_branch,
            &mr.iid.to_string(),
        )
        .await?;

    // Update MR state
    state
        .db()
        .merge_requests()
        .update_state(db_mr.id, mr_state)
        .await?;

    // Update branch status and MR reference
    let branch_status = match mr_state {
        stkd_db::MergeRequestState::Merged => stkd_db::BranchStatus::Merged,
        stkd_db::MergeRequestState::Closed => stkd_db::BranchStatus::Closed,
        _ => stkd_db::BranchStatus::Active,
    };
    state
        .db()
        .branches()
        .update_status(branch.id, branch_status)
        .await?;
    state
        .db()
        .branches()
        .set_mr(branch.id, Some(db_mr.id))
        .await?;

    Ok(())
}

/// Build webhook routes.
pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/github", post(github_webhook))
        .route("/gitlab", post(gitlab_webhook))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ServerConfig;
    use axum::http::{HeaderValue, StatusCode};
    use axum::response::IntoResponse;

    const SECRET: &str = "It's a Secret to Everybody";
    const GITHUB_BODY: &[u8] = b"{\"zen\":\"Keep it logically awesome.\"}";
    const GITLAB_BODY: &[u8] = b"{\"object_kind\":\"ping\"}";

    async fn state_with(github: Option<&str>, gitlab: Option<&str>) -> AppState {
        let mut config = ServerConfig::test();
        config.webhooks.github_secret = github.map(str::to_string);
        config.webhooks.gitlab_secret = gitlab.map(str::to_string);
        let db = stkd_db::create_pool(&config.database).await.unwrap();
        AppState::new(db, config)
    }

    fn sign(secret: &str, body: &[u8]) -> String {
        let mut mac = HmacSha256::new_from_slice(secret.as_bytes()).unwrap();
        mac.update(body);
        format!("sha256={}", hex::encode(mac.finalize().into_bytes()))
    }

    fn github_headers(signature: Option<&str>) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert("X-GitHub-Event", HeaderValue::from_static("ping"));
        if let Some(sig) = signature {
            headers.insert("X-Hub-Signature-256", HeaderValue::from_str(sig).unwrap());
        }
        headers
    }

    fn gitlab_headers(token: Option<&str>) -> HeaderMap {
        let mut headers = HeaderMap::new();
        if let Some(token) = token {
            headers.insert("X-Gitlab-Token", HeaderValue::from_str(token).unwrap());
        }
        headers
    }

    fn status<T>(result: ApiResult<T>) -> StatusCode {
        match result {
            Ok(_) => StatusCode::OK,
            Err(e) => e.into_response().status(),
        }
    }

    #[test]
    fn github_signature_matches_documented_example() {
        // Example from GitHub's "Validating webhook deliveries" documentation.
        let mut headers = HeaderMap::new();
        headers.insert(
            "X-Hub-Signature-256",
            HeaderValue::from_static(
                "sha256=757107ea0eb2509fc211221cce984b8a37570b6d7586c22c46f4379c8b043e17",
            ),
        );
        assert!(verify_github_signature(Some(SECRET), &headers, b"Hello, World!").is_ok());
    }

    #[tokio::test]
    async fn github_valid_signature_accepted() {
        let state = state_with(Some(SECRET), None).await;
        let sig = sign(SECRET, GITHUB_BODY);
        let res = github_webhook(
            State(state),
            github_headers(Some(&sig)),
            Bytes::from_static(GITHUB_BODY),
        )
        .await;
        assert_eq!(status(res), StatusCode::OK);
    }

    #[tokio::test]
    async fn github_invalid_signature_rejected() {
        let state = state_with(Some(SECRET), None).await;
        for sig in [
            sign("wrong-secret", GITHUB_BODY),
            sign(SECRET, b"tampered body"),
            "sha256=not-hex".to_string(),
            "sha1=0123".to_string(),
        ] {
            let res = github_webhook(
                State(state.clone()),
                github_headers(Some(&sig)),
                Bytes::from_static(GITHUB_BODY),
            )
            .await;
            assert_eq!(status(res), StatusCode::UNAUTHORIZED, "signature {sig}");
        }
    }

    #[tokio::test]
    async fn github_missing_signature_rejected() {
        let state = state_with(Some(SECRET), None).await;
        let res = github_webhook(
            State(state),
            github_headers(None),
            Bytes::from_static(GITHUB_BODY),
        )
        .await;
        assert_eq!(status(res), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn github_rejected_when_no_secret_configured() {
        let state = state_with(None, Some(SECRET)).await;
        let sig = sign(SECRET, GITHUB_BODY);
        let res = github_webhook(
            State(state),
            github_headers(Some(&sig)),
            Bytes::from_static(GITHUB_BODY),
        )
        .await;
        assert_eq!(status(res), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn gitlab_valid_token_accepted() {
        let state = state_with(None, Some(SECRET)).await;
        let res = gitlab_webhook(
            State(state),
            gitlab_headers(Some(SECRET)),
            Bytes::from_static(GITLAB_BODY),
        )
        .await;
        assert_eq!(status(res), StatusCode::OK);
    }

    #[tokio::test]
    async fn gitlab_invalid_token_rejected() {
        let state = state_with(None, Some(SECRET)).await;
        for token in ["wrong", "", "It's a Secret to Everybody!"] {
            let res = gitlab_webhook(
                State(state.clone()),
                gitlab_headers(Some(token)),
                Bytes::from_static(GITLAB_BODY),
            )
            .await;
            assert_eq!(status(res), StatusCode::UNAUTHORIZED, "token {token:?}");
        }
    }

    #[tokio::test]
    async fn gitlab_missing_token_rejected() {
        let state = state_with(None, Some(SECRET)).await;
        let res = gitlab_webhook(
            State(state),
            gitlab_headers(None),
            Bytes::from_static(GITLAB_BODY),
        )
        .await;
        assert_eq!(status(res), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn gitlab_rejected_when_no_secret_configured() {
        let state = state_with(Some(SECRET), None).await;
        let res = gitlab_webhook(
            State(state),
            gitlab_headers(Some(SECRET)),
            Bytes::from_static(GITLAB_BODY),
        )
        .await;
        assert_eq!(status(res), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn verified_but_malformed_payload_is_bad_request() {
        let state = state_with(Some(SECRET), None).await;
        let body: &[u8] = b"not json";
        let sig = sign(SECRET, body);
        let res = github_webhook(
            State(state),
            github_headers(Some(&sig)),
            Bytes::from_static(body),
        )
        .await;
        assert_eq!(status(res), StatusCode::BAD_REQUEST);
    }
}
