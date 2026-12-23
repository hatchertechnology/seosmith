//! HTP keeps the queue of website scans. [`run_scans`] asks it for the next one,
//! says "still working" while that scan is open, stops it when told to and
//! reports a failure. The finished report goes out through the delivery loop.
use crate::{
    generation_error::JobErrorCode,
    model::CrawlRequest,
    store::{RequestConflict, ScanProgress, Store},
};
use anyhow::{Result, ensure};
use reqwest::{Client, StatusCode, redirect::Policy};
use serde_json::{Value, json};
use std::time::Duration;
use tokio::{sync::watch, time::Instant};
use url::Url;
use uuid::Uuid;

const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_ANSWER_BYTES: usize = 16 * 1024;
/// The failure code for a scan this worker cannot take.
const INVALID_REQUEST: &str = "invalid_scan_request";
/// How often a refused scan is reported before it is left to HTP, which hands
/// it out again.
const REFUSAL_TRIES: u8 = 3;
/// How often saving a claimed scan is tried before HTP is asked for it again.
/// HTP counts how often it hands a scan out, which ends one that can never be
/// saved.
const SAVE_TRIES: u8 = 5;

/// A failed request. Fixed words only: the address and the answer are never
/// part of it.
#[derive(Debug)]
enum ScanError {
    Unreachable,
    Status(StatusCode),
    Answer,
}
impl std::fmt::Display for ScanError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unreachable => f.write_str("HTP could not be reached"),
            Self::Status(status) => write!(f, "HTP refused the request ({})", status.as_u16()),
            Self::Answer => f.write_str("HTP's answer was not understood"),
        }
    }
}
impl std::error::Error for ScanError {}

/// A fixed label for the kind of a failed step, never the error's own message:
/// the store's can hold saved content.
fn reason(error: &anyhow::Error) -> String {
    for cause in error.chain() {
        if let Some(error) = cause.downcast_ref::<ScanError>() {
            return error.to_string();
        }
        if let Some(error) = cause.downcast_ref::<sqlx::Error>() {
            return store_reason(error).into();
        }
        if cause.is::<serde_json::Error>() {
            return "decode_error".into();
        }
    }
    "unclassified".into()
}

fn store_reason(error: &sqlx::Error) -> &'static str {
    let code = match error {
        sqlx::Error::Database(error) => error.code().and_then(|code| code.parse::<u32>().ok()),
        sqlx::Error::PoolTimedOut => return "store_busy",
        sqlx::Error::Io(_) => return "store_io_error",
        _ => None,
    };
    // SQLite's primary result code is the low byte of the extended one.
    match code.map(|code| code & 0xff) {
        Some(5 | 6) => "store_busy",
        Some(8) => "store_read_only",
        Some(10) => "store_io_error",
        Some(11 | 26) => "store_corrupt",
        Some(13) => "store_full",
        _ => "store_error",
    }
}

/// HTP's scanner routes. `base` ends in `/integrations/seosmith/scans`.
pub struct ScanClient {
    client: Client,
    base: Url,
    token: String,
}
impl ScanClient {
    pub fn new(base: Url, token: String) -> Result<Self> {
        ensure!(
            token.len() >= 32,
            "HTP token must be at least 32 characters"
        );
        Ok(Self {
            client: Client::builder()
                .redirect(Policy::none())
                .no_proxy()
                .timeout(REQUEST_TIMEOUT)
                .build()?,
            base,
            token,
        })
    }
    /// The next scan, if HTP has one. It is not validated here.
    pub async fn claim(&self) -> Result<Option<CrawlRequest>> {
        let Some(body) = self.post("claim", None).await? else {
            return Ok(None);
        };
        Ok(Some(
            serde_json::from_slice(&body).map_err(|_| ScanError::Answer)?,
        ))
    }
    /// Says "still working". False means HTP no longer wants the scan.
    pub async fn report(&self, id: Uuid) -> Result<bool> {
        let answer = self.answer(&format!("{id}/report"), None).await?;
        Ok(answer["continue"].as_bool().ok_or(ScanError::Answer)?)
    }
    /// Tells HTP that the scan failed with `code`.
    pub async fn fail(&self, id: Uuid, code: &str) -> Result<()> {
        let body = json!({"code": code});
        let answer = self.answer(&format!("{id}/fail"), Some(body)).await?;
        ensure!(answer["ok"] == true, ScanError::Answer);
        Ok(())
    }
    async fn answer(&self, path: &str, body: Option<Value>) -> Result<Value> {
        let body = self.post(path, body).await?.ok_or(ScanError::Answer)?;
        Ok(serde_json::from_slice(&body).map_err(|_| ScanError::Answer)?)
    }
    /// The body of a 200 answer; `None` for a 204.
    async fn post(&self, path: &str, body: Option<Value>) -> Result<Option<Vec<u8>>> {
        let mut request = self
            .client
            .post(format!(
                "{}/{path}",
                self.base.as_str().trim_end_matches('/')
            ))
            .bearer_auth(&self.token);
        if let Some(body) = body {
            request = request.json(&body);
        }
        // reqwest's errors name the address, so none of them is passed on.
        let mut response = request.send().await.map_err(|_| ScanError::Unreachable)?;
        match response.status() {
            StatusCode::OK => {}
            StatusCode::NO_CONTENT => return Ok(None),
            status => return Err(ScanError::Status(status).into()),
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|_| ScanError::Unreachable)? {
            ensure!(
                bytes.len() + chunk.len() <= MAX_ANSWER_BYTES,
                ScanError::Answer
            );
            bytes.extend_from_slice(&chunk);
        }
        Ok(Some(bytes))
    }
}

#[derive(Clone, Copy, Debug)]
pub struct ScanTiming {
    /// How often the store is looked at.
    pub poll: Duration,
    /// How often "still working" is sent.
    pub heartbeat: Duration,
    /// How often HTP is asked for a scan when there is none.
    pub idle: Duration,
    /// The longest wait after repeated errors.
    pub max_backoff: Duration,
}
impl Default for ScanTiming {
    fn default() -> Self {
        Self {
            poll: Duration::from_secs(5),
            heartbeat: Duration::from_mins(1),
            idle: Duration::from_secs(30),
            max_backoff: Duration::from_mins(5),
        }
    }
}

/// Takes scans from HTP until `stop` is set.
pub async fn run_scans(
    store: Store,
    client: ScanClient,
    timing: ScanTiming,
    mut stop: watch::Receiver<bool>,
) {
    let mut scans = Scans {
        store,
        client,
        timing,
        backoff: timing.idle,
        retry_at: Instant::now(),
        beat: None,
        unsaved: None,
        refused: None,
        logged: None,
    };
    // Dropping the loop also gives up the request or wait it is in.
    tokio::select! {
        biased;
        () = async { let _ = stop.wait_for(|stop| *stop).await; } => {}
        () = scans.run() => {}
    }
}

struct Scans {
    store: Store,
    client: ScanClient,
    timing: ScanTiming,
    /// The wait after the last error.
    backoff: Duration,
    /// No claim and no failure report before this. "Still working" keeps its
    /// own times.
    retry_at: Instant,
    /// The open scan and when it is next due for "still working".
    beat: Option<(Uuid, Instant)>,
    /// A claimed scan that the store did not take yet, and the tries left.
    unsaved: Option<(CrawlRequest, u8)>,
    /// A claimed scan that was not accepted, and the tries left to say so.
    refused: Option<(Uuid, u8)>,
    /// Why the last step failed and when that was logged; `None` after a good one.
    logged: Option<(String, Instant)>,
}
impl Scans {
    async fn run(&mut self) {
        loop {
            match self.step().await {
                Ok(()) => self.logged = None,
                Err(error) => {
                    self.backoff = (self.backoff * 2).min(self.timing.max_backoff);
                    self.retry_at = Instant::now() + self.backoff;
                    self.log(reason(&error));
                }
            }
            let now = Instant::now();
            let mut wake = now + self.timing.poll;
            if let Some((_, due)) = self.beat
                && due > now
            {
                wake = wake.min(due);
            }
            tokio::time::sleep_until(wake).await;
        }
    }

    /// Logs a failure, but not at every poll while it stays the same.
    fn log(&mut self, reason: String) {
        if self
            .logged
            .as_ref()
            .is_some_and(|(last, at)| *last == reason && at.elapsed() < self.timing.max_backoff)
        {
            return;
        }
        tracing::warn!(reason, "scan queue step failed");
        self.logged = Some((reason, Instant::now()));
    }

    async fn step(&mut self) -> Result<()> {
        let Some((id, progress)) = self.store.open_scan().await? else {
            self.beat = None;
            return self.ask().await;
        };
        // An open scan is a saved one, also when saving it reported an error.
        self.unsaved = None;
        if progress == ScanProgress::Delivered {
            return self.close(id).await;
        }
        if self
            .beat
            .is_none_or(|(beaten, due)| beaten != id || Instant::now() >= due)
        {
            self.beat = Some((id, Instant::now() + self.timing.heartbeat));
            match self.client.report(id).await {
                Ok(true) => {}
                Ok(false) => {
                    // If the store fails here, HTP is asked again at the next poll.
                    self.beat = None;
                    self.store.stop_scan(&id.to_string()).await?;
                    tracing::info!(run_id=%id, "scan stopped by HTP");
                    self.succeeded(Duration::ZERO);
                    return Ok(());
                }
                Err(error) => {
                    tracing::warn!(run_id=%id, reason=%error, "could not say still working");
                }
            }
        }
        if let ScanProgress::Failed(code) = progress
            && Instant::now() >= self.retry_at
        {
            self.send_failure(id, &code).await?;
            self.close(id).await?;
        }
        Ok(())
    }

    /// With no open scan: reports a refused one, or asks for the next.
    async fn ask(&mut self) -> Result<()> {
        if Instant::now() < self.retry_at {
            return Ok(());
        }
        if let Some((id, tries)) = self.refused {
            let sent = self.client.fail(id, INVALID_REQUEST).await;
            self.refused = (sent.is_err() && tries > 1).then_some((id, tries - 1));
            sent?;
            self.succeeded(self.timing.idle);
            return Ok(());
        }
        if let Some((request, tries)) = self.unsaved.take() {
            return self.accept(request, tries).await;
        }
        if !self.store.idle().await? {
            return Ok(());
        }
        let Some(request) = self.client.claim().await? else {
            self.succeeded(self.timing.idle);
            return Ok(());
        };
        self.accept(request, SAVE_TRIES).await
    }

    /// Saves a claimed scan, or keeps it for the next try when the store fails.
    async fn accept(&mut self, request: CrawlRequest, tries: u8) -> Result<()> {
        let id = request.request_id;
        if request.validate().is_ok() && request.url.scheme() == "https" {
            match self.store.submit_scan(&request).await {
                Ok(()) => {
                    self.succeeded(Duration::ZERO);
                    tracing::info!(run_id=%id, "scan received");
                    return Ok(());
                }
                Err(error) if error.is::<RequestConflict>() => {}
                Err(error) => {
                    self.unsaved = (tries > 1).then_some((request, tries - 1));
                    return Err(error);
                }
            }
        }
        tracing::warn!(run_id=%id, code = INVALID_REQUEST, "scan not accepted");
        self.refused = Some((id, REFUSAL_TRIES));
        self.succeeded(Duration::ZERO);
        Ok(())
    }

    async fn send_failure(&self, id: Uuid, code: &str) -> Result<()> {
        let fallback = JobErrorCode::CrawlInternalError.as_str();
        let mut code = if is_code(code) { code } else { fallback };
        match self.client.fail(id, code).await {
            Err(error)
                if code != fallback
                    && matches!(
                        error.downcast_ref(),
                        Some(ScanError::Status(StatusCode::BAD_REQUEST))
                    ) =>
            {
                code = fallback;
                self.client.fail(id, code).await?;
            }
            sent => sent?,
        }
        // `code` is one of HTP's fixed words, never the saved text as it was.
        tracing::info!(run_id=%id, code, "scan failure reported");
        Ok(())
    }

    async fn close(&mut self, id: Uuid) -> Result<()> {
        self.store.close_scan(&id.to_string()).await?;
        tracing::info!(run_id=%id, "scan closed");
        self.beat = None;
        self.succeeded(Duration::ZERO);
        Ok(())
    }

    /// Ends any back-off; the next claim or failure report waits for `wait`.
    fn succeeded(&mut self, wait: Duration) {
        self.backoff = self.timing.idle;
        self.retry_at = Instant::now() + wait;
    }
}

/// HTP's pattern for a failure code: `^[a-z0-9_]{1,64}$`.
fn is_code(text: &str) -> bool {
    (1..=64).contains(&text.len())
        && text
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
}
