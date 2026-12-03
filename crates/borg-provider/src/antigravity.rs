//! Google Antigravity account access through the official CLI, never its tokens.

use anyhow::{Context, Result, ensure};
use chrono::{DateTime, Utc};
use serde_json::Value;
use tokio::process::Command;

pub fn command() -> Command {
    let mut command = Command::new("agy");
    command
        .kill_on_drop(true)
        .env_remove("GEMINI_API_KEY")
        .env_remove("GOOGLE_API_KEY");
    command
}

pub async fn version() -> Option<String> {
    let output = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        command().arg("--version").output(),
    )
    .await
    .ok()?
    .ok()?;
    if !output.status.success() {
        return None;
    }
    let version = String::from_utf8_lossy(&output.stdout).trim().to_string();
    (!version.is_empty()).then_some(version)
}

#[derive(Debug)]
pub struct QuotaWindow {
    pub label: String,
    pub remaining_fraction: f64,
    pub resets_at: Option<DateTime<Utc>>,
}

pub async fn quota() -> Result<Vec<QuotaWindow>> {
    let output = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        command().args(["usage", "--json"]).output(),
    )
    .await
    .context("Antigravity quota probe timed out")?
    .context("start agy; install the official Antigravity CLI")?;
    ensure!(
        output.status.success(),
        "Antigravity usage is unavailable; run agy acp --login on this host"
    );
    let data: Value = serde_json::from_slice(&output.stdout).context("invalid agy usage output")?;
    ensure!(
        data["status"] == "SUCCESS" && data["command"]["name"] == "usage",
        "Antigravity did not return account usage"
    );
    Ok(data
        .pointer("/command/data/groups")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|group| group["name"] == "Gemini Models")
        .flat_map(|group| group["buckets"].as_array().into_iter().flatten())
        .filter_map(|bucket| {
            Some(QuotaWindow {
                label: bucket["name"].as_str()?.to_string(),
                remaining_fraction: bucket["remaining_fraction"].as_f64()?,
                resets_at: bucket["reset_time"]
                    .as_str()
                    .and_then(|time| time.parse().ok()),
            })
        })
        .collect())
}
