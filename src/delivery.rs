use crate::{
    model::{DeliveryEnvelope, DeliveryReceipt},
    store::Store,
};
use anyhow::{Result, ensure};
use reqwest::{Client, Response, StatusCode, redirect::Policy};
use std::time::Duration;
use url::Url;
/// HTP's maximum decoded `report_json` size, in UTF-8 bytes.
/// Keep synchronized with the HTP receiver's `report_limit` contract.
pub const HTP_MAX_REPORT_BYTES: usize = 4_952_756;

#[derive(Debug)]
struct HtpReportLimit;
impl std::fmt::Display for HtpReportLimit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "HTP rejected an oversized report")
    }
}
impl std::error::Error for HtpReportLimit {}

/// A non-success HTP response that is not retried: the receiver judged these exact
/// bytes (422 semantic mismatch or evidence failure, 409 delivery conflict).
#[derive(Debug)]
pub struct HtpTerminal(pub StatusCode);
impl std::fmt::Display for HtpTerminal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "HTP rejected delivery ({})", self.0.as_u16())
    }
}
impl std::error::Error for HtpTerminal {}

/// Any other non-success status. Retried, as before.
#[derive(Debug)]
pub struct HtpStatus(pub StatusCode);
impl std::fmt::Display for HtpStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "HTP rejected delivery ({})", self.0.as_u16())
    }
}
impl std::error::Error for HtpStatus {}

/// HTP was reached and says that this report took too long: to arrive, to check
/// or to save. Retried like [`HtpStatus`], but for an HTP scan only a few times.
#[derive(Debug)]
pub struct HtpTooSlow;
impl std::fmt::Display for HtpTooSlow {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "HTP took too long over the report")
    }
}
impl std::error::Error for HtpTooSlow {}

/// The error codes HTP sends with 503 for a report that took too long. Its other
/// codes, and any 503 without one (a gateway's), are an outage.
const TOO_SLOW: [&str; 3] = ["body_timeout", "validation_timeout", "commit_timeout"];

/// The longest answer that is read.
const MAX_ANSWER_BYTES: usize = 4096;

async fn is_too_slow(mut response: Response) -> bool {
    #[derive(serde::Deserialize)]
    struct Refusal {
        error: String,
    }
    if response.status() != StatusCode::SERVICE_UNAVAILABLE {
        return false;
    }
    let mut bytes = Vec::new();
    while let Ok(Some(chunk)) = response.chunk().await {
        if bytes.len() + chunk.len() > MAX_ANSWER_BYTES {
            return false;
        }
        bytes.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&bytes).is_ok_and(|Refusal { error }| TOO_SLOW.contains(&error.as_str()))
}

#[derive(Clone)]
pub struct Delivery {
    client: Client,
    endpoint: Url,
    token: String,
    /// True only for the schema 4 route (`.../policy-audits`). The legacy
    /// `/audits` route can return 422 from axum's `Json` extractor, so there
    /// 409/422 stay retryable as before.
    terminal_rejections: bool,
}
impl Delivery {
    pub fn new(endpoint: Url, token: String) -> Result<Self> {
        ensure!(
            token.len() >= 32,
            "HTP token must be at least 32 characters"
        );
        let terminal_rejections = endpoint
            .path()
            .trim_end_matches('/')
            .ends_with("/policy-audits");
        Ok(Self {
            client: Client::builder()
                .redirect(Policy::none())
                .no_proxy()
                .connect_timeout(Duration::from_secs(5))
                .timeout(Duration::from_secs(30))
                .build()?,
            endpoint,
            token,
            terminal_rejections,
        })
    }
    pub async fn send(&self, id: &str, body: String, sha: &str) -> Result<()> {
        let oversized = body.len() > HTP_MAX_REPORT_BYTES;
        let delivery_id = id.parse()?;
        let envelope = DeliveryEnvelope {
            delivery_id,
            sha256: sha.into(),
            report_json: body,
        };
        let mut response = self
            .client
            .post(self.endpoint.clone())
            .bearer_auth(&self.token)
            .header("Idempotency-Key", id)
            .json(&envelope)
            .send()
            .await?;
        if oversized && response.status() == StatusCode::PAYLOAD_TOO_LARGE {
            return Err(HtpReportLimit.into());
        }
        match response.status() {
            status if status.is_success() => {}
            status @ (StatusCode::UNPROCESSABLE_ENTITY | StatusCode::CONFLICT)
                if self.terminal_rejections =>
            {
                return Err(HtpTerminal(status).into());
            }
            status => {
                return Err(if is_too_slow(response).await {
                    HtpTooSlow.into()
                } else {
                    HtpStatus(status).into()
                });
            }
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await? {
            ensure!(
                bytes.len() + chunk.len() <= MAX_ANSWER_BYTES,
                "oversized receipt"
            );
            bytes.extend_from_slice(&chunk);
        }
        let receipt: DeliveryReceipt = serde_json::from_slice(&bytes)?;
        ensure!(
            receipt.accepted && receipt.delivery_id == delivery_id && receipt.sha256 == sha,
            "HTP receipt mismatch"
        );
        Ok(())
    }
    pub async fn tick(&self, store: &Store) -> Result<bool> {
        let Some((id, body, sha, attempt)) = store.pending().await? else {
            return Ok(false);
        };
        match self.send(&id, body, &sha).await {
            Ok(()) => {
                store.delivered(&id, &sha).await?;
                tracing::info!(run_id=%id,"HTP delivery acknowledged");
            }
            Err(error) if error.is::<HtpReportLimit>() => {
                store.delivery_too_large(&id, &sha).await?;
                tracing::warn!(run_id=%id,"HTP report exceeds receiver limit");
            }
            Err(error) if error.is::<HtpTerminal>() => {
                let code = match error.downcast_ref::<HtpTerminal>() {
                    Some(HtpTerminal(StatusCode::CONFLICT)) => "htp_delivery_conflict",
                    _ => "htp_semantic_mismatch",
                };
                store.delivery_rejected(&id, &sha, code).await?;
                tracing::warn!(run_id=%id, code, "HTP rejected the report; not retrying");
            }
            Err(error) if error.is::<HtpTooSlow>() => {
                if store.retry_too_slow(&id, attempt).await? {
                    let code = "report_upload_timeout";
                    tracing::warn!(run_id=%id, code, "HTP delivery abandoned");
                } else {
                    tracing::warn!(run_id=%id,"HTP delivery failed");
                }
            }
            Err(_) => {
                if store.retry(&id, attempt).await? {
                    let code = "htp_delivery_expired";
                    tracing::warn!(run_id=%id, code, "HTP delivery abandoned");
                } else {
                    tracing::warn!(run_id=%id,"HTP delivery failed");
                }
            }
        }
        Ok(true)
    }
}
