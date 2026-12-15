//! Client for the self-hosted transcription service shipped in `services/transcribe`.

use std::fmt;
use std::path::Path;
use std::time::Duration;

use anyhow::{anyhow, Context, Result};
use serde_json::Value;

use crate::config::{check_service_url, Config};

const CLIENT: &str = concat!("talia-desktop/", env!("CARGO_PKG_VERSION"));

#[derive(Debug)]
pub enum Submitted {
    /// The service completed transcription inline and returned its identifier and full response.
    Transcript { id: String, raw: String },
}

/// An HTTP error from the configured transcription service.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ServiceError {
    Unauthorized,
    RateLimited { retry_after: Option<Duration> },
    Status { status: u16, detail: String },
}

impl fmt::Display for ServiceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unauthorized => write!(f, "the service rejected the token; check it in Settings"),
            Self::RateLimited { retry_after } => {
                write!(f, "upload limit reached; try again {}", wait_text(*retry_after))
            }
            Self::Status { status, detail } => match reqwest::StatusCode::from_u16(*status) {
                Ok(code) => write!(f, "service returned {code}: {detail}"),
                Err(_) => write!(f, "service returned {status}: {detail}"),
            },
        }
    }
}

impl std::error::Error for ServiceError {}

pub fn wait_text(wait: Option<Duration>) -> String {
    let Some(wait) = wait else { return "in an hour".into() };
    let seconds = wait.as_secs() + u64::from(wait.subsec_nanos() > 0);
    let (n, unit) = match seconds {
        0 => return "now".into(),
        1..=59 => (seconds, "second"),
        60..=3599 => (seconds.div_ceil(60), "minute"),
        _ => (seconds.div_ceil(3600), "hour"),
    };
    format!("in {n} {unit}{}", if n == 1 { "" } else { "s" })
}

fn base(cfg: &Config) -> Result<String> {
    check_service_url("Server", &cfg.endpoint)?;
    Ok(cfg.endpoint.trim().trim_end_matches('/').to_string())
}

fn detail_of(body: &str) -> String {
    serde_json::from_str::<Value>(body)
        .ok()
        .and_then(|v| v.get("detail").map(|d| d.as_str().map_or(d.to_string(), str::to_string)))
        .unwrap_or_else(|| body.chars().take(200).collect())
}

async fn check(response: reqwest::Response) -> Result<reqwest::Response> {
    let status = response.status();
    if status.is_success() {
        return Ok(response);
    }
    let retry_after = response
        .headers()
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse::<u64>().ok())
        .map(Duration::from_secs);
    let body = response.text().await.unwrap_or_default();
    let detail = detail_of(&body);
    let error = match status.as_u16() {
        401 | 403 => ServiceError::Unauthorized,
        429 => ServiceError::RateLimited { retry_after },
        code => ServiceError::Status { status: code, detail },
    };
    Err(error.into())
}

pub const MAX_UPLOAD_BYTES: u64 = 500 * 1024 * 1024;

pub async fn submit(cfg: &Config, wav: &Path, _title: &str, _recorded_at: &str) -> Result<Submitted> {
    let base = base(cfg)?;
    let size = std::fs::metadata(wav).context("reading recording")?.len();
    if size > MAX_UPLOAD_BYTES {
        return Err(anyhow!(
            "this recording is {} MB, over the 500 MB upload limit; TALIA splits new recordings into 2-hour segments",
            size / (1024 * 1024)
        ));
    }
    let bytes = read_file(wav).await?;
    let file_name = wav.file_name().and_then(|n| n.to_str()).unwrap_or("recording.wav").to_string();
    let mut form = reqwest::multipart::Form::new().part(
        "file",
        reqwest::multipart::Part::bytes(bytes)
            .file_name(file_name)
            .mime_str("audio/wav")?,
    );
    if let Some(n) = cfg.num_speakers {
        form = form.text("num_speakers", n.to_string());
    }
    let response = reqwest::Client::builder()
        .timeout(Duration::from_secs(30 * 60))
        .user_agent(CLIENT)
        .build()?
        .post(format!("{base}/v1/transcriptions"))
        .bearer_auth(cfg.api_token.trim())
        .multipart(form)
        .send()
        .await
        .with_context(|| format!("could not reach {base}"))?;
    let raw = check(response).await?.text().await?;
    let value: Value = serde_json::from_str(&raw).context("unexpected transcription response")?;
    let id = value.get("id").and_then(Value::as_str).filter(|id| !id.is_empty())
        .ok_or_else(|| anyhow!("transcription service returned no identifier"))?
        .to_string();
    Ok(Submitted::Transcript { id, raw })
}

pub async fn test(cfg: &Config) -> Result<String> {
    let base = base(cfg)?;
    let response = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .user_agent(CLIENT)
        .build()?
        .get(format!("{base}/healthz"))
        .send()
        .await
        .with_context(|| format!("could not reach {base}"))?;
    let body: Value = check(response).await?.json().await.unwrap_or_default();
    let name = body.get("backend").and_then(Value::as_str).unwrap_or("unknown");
    Ok(format!("Connected · {name} backend"))
}

async fn read_file(path: &Path) -> Result<Vec<u8>> {
    let path = path.to_path_buf();
    tauri::async_runtime::spawn_blocking(move || std::fs::read(&path))
        .await?
        .context("reading recording")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_oversized_recording_is_refused_before_reading_it() {
        let dir = tempfile::tempdir().unwrap();
        let wav = dir.path().join("long.wav");
        std::fs::File::create(&wav).unwrap().set_len(600 * 1024 * 1024).unwrap();
        let cfg = Config::default();
        let err = tauri::async_runtime::block_on(submit(&cfg, &wav, "t", "")).unwrap_err();
        assert!(err.to_string().contains("over the 500 MB upload limit"), "{err}");
    }

    #[test]
    fn local_service_errors_keep_their_status_and_retry_hint() {
        assert_eq!(
            ServiceError::RateLimited { retry_after: Some(Duration::from_secs(600)) }.to_string(),
            "upload limit reached; try again in 10 minutes"
        );
        assert_eq!(wait_text(None), "in an hour");
        assert_eq!(wait_text(Some(Duration::from_secs(61))), "in 2 minutes");
        assert!(ServiceError::Unauthorized.to_string().contains("rejected the token"));
    }
}
