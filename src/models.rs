use serde::Deserialize;
use std::collections::HashMap;
use std::fmt;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SystemType {
    Nixos,
    Darwin,
    SystemManager,
}

impl SystemType {
    pub fn parse(s: &str) -> Result<Self, String> {
        match s {
            "nixos" => Ok(SystemType::Nixos),
            "darwin" => Ok(SystemType::Darwin),
            "system-manager" => Ok(SystemType::SystemManager),
            other => Err(format!("unsupported system type: {other}")),
        }
    }
}

impl fmt::Display for SystemType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SystemType::Nixos => write!(f, "nixos"),
            SystemType::Darwin => write!(f, "darwin"),
            SystemType::SystemManager => write!(f, "system-manager"),
        }
    }
}

#[derive(Debug, Clone)]
pub struct JobSpec {
    pub hostname: String,
    pub system: SystemType,
    pub user: String,
    pub drv_path: String,
    pub out_path: String,
}

impl JobSpec {
    /// The SSH target string (`user@hostname`) for this deployment.
    pub fn target(&self) -> String {
        format!("{}@{}", self.user, self.hostname)
    }
}

/// One entry from `nix build --json`.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BuildResult {
    pub drv_path: Option<String>,
    pub outputs: HashMap<String, String>,
}

/// One JSON-Lines record emitted by `nix-eval-jobs`.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NixEvalJobsResult {
    pub attr: String,
    pub attr_path: Option<Vec<String>>,
    pub drv_path: Option<String>,
    pub error: Option<String>,
    pub extra_value: Option<NodeMetadata>,
    pub outputs: Option<HashMap<String, String>>,
    pub system: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NodeMetadata {
    pub hostname: Option<String>,
    pub user: Option<String>,
    #[serde(rename = "type")]
    pub type_name: Option<String>,
    #[serde(default)]
    pub unknown_skips: Vec<String>,
}
