//! OS deployments, read from `rpm-ostree status --json`.

use std::process::Command;

use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Deployment {
    pub id: String,
    pub version: Option<String>,
    /// Container image the deployment was built from, if any.
    pub image: Option<String>,
    pub booted: bool,
    pub pinned: bool,
    pub staged: bool,
    /// Packages the user asked to layer on top of the image.
    pub layered_packages: Vec<String>,
    /// Unix timestamp of the deployment's commit.
    pub timestamp: Option<i64>,
}

/// `None` if rpm-ostree isn't available (not an rpm-ostree system).
pub fn deployments() -> Option<Vec<Deployment>> {
    let out = Command::new("rpm-ostree")
        .args(["status", "--json"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let v: Value = serde_json::from_slice(&out.stdout).ok()?;
    let str_of = |d: &Value, k: &str| d.get(k).and_then(Value::as_str).map(str::to_owned);
    let bool_of = |d: &Value, k: &str| d.get(k).and_then(Value::as_bool).unwrap_or(false);
    Some(
        v.get("deployments")?
            .as_array()?
            .iter()
            .map(|d| Deployment {
                id: str_of(d, "id").unwrap_or_default(),
                version: str_of(d, "version"),
                image: str_of(d, "container-image-reference"),
                booted: bool_of(d, "booted"),
                pinned: bool_of(d, "pinned"),
                staged: bool_of(d, "staged"),
                layered_packages: d
                    .get("requested-packages")
                    .and_then(Value::as_array)
                    .map(|a| {
                        a.iter()
                            .filter_map(|p| p.as_str().map(str::to_owned))
                            .collect()
                    })
                    .unwrap_or_default(),
                timestamp: d.get("timestamp").and_then(Value::as_i64),
            })
            .collect(),
    )
}
