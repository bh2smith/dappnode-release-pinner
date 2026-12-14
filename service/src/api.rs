//! The HTTP contract between the Action and the service.
//!
//! `docs/api.md` describes it for people, and `action/src/api.ts` mirrors these
//! types for the Action. Change all three together.

use serde::{Deserialize, Serialize};

/// `POST` requests a pin; `GET` with `package`, `tag` and `architecture`
/// query parameters reads the caller's own record.
pub const PINS_PATH: &str = "/v1/pins";

/// The body of a pin request. The repository comes from the caller's OIDC
/// token, never from the request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PinRequest {
    pub release_id: u64,
    pub tag: String,
    pub package: String,
    pub architecture: String,
}

/// The body of a successful pin request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PinResponse {
    pub cid: String,
    pub ipfs_path: String,
    pub installer_link: String,
}

impl PinResponse {
    /// Builds the response for a pinned directory. The installer link is the
    /// configured prefix followed by `/ipfs/<CID>`, encoded once.
    pub fn new(cid: &str, installer_base: &str) -> Self {
        Self {
            cid: cid.to_owned(),
            ipfs_path: format!("/ipfs/{cid}"),
            installer_link: format!("{installer_base}%2Fipfs%2F{cid}"),
        }
    }
}

/// One verified file in a pinned directory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PinnedFile {
    pub name: String,
    pub size: u64,
    /// Lowercase hex SHA-256 digest.
    pub sha256: String,
}

/// The body of a status read: the record for the caller's own release.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatusResponse {
    pub release_id: u64,
    #[serde(flatten)]
    pub pin: PinResponse,
    /// Sorted by name.
    pub files: Vec<PinnedFile>,
}

/// The step at which a request failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Step {
    /// The OIDC token is missing, invalid, expired or replayed.
    Authenticate,
    /// The token's identity may not pin this package, tag or architecture.
    Authorize,
    /// The release or its assets could not be fetched from GitHub.
    Fetch,
    /// The release does not match the request or its files fail verification,
    /// including changed assets under an already pinned tag.
    Verify,
    /// A storage limit, the free-space reserve or the concurrency cap was hit.
    Capacity,
    /// Importing or pinning in IPFS failed.
    Pin,
    /// Persisting the pin record failed.
    Record,
    /// A status read found no record for the caller's release.
    NotFound,
}

impl Step {
    /// Permission, integrity and quota failures need an operator; retrying
    /// the same request will fail again. The others may succeed on retry.
    pub fn needs_operator(self) -> bool {
        matches!(self, Step::Authorize | Step::Verify | Step::Capacity)
    }
}

/// The body of every failed request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ErrorResponse {
    pub step: Step,
    pub message: String,
    pub operator_action: bool,
}

impl ErrorResponse {
    pub fn new(step: Step, message: impl Into<String>) -> Self {
        Self {
            step,
            message: message.into(),
            operator_action: step.needs_operator(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn installer_link_encodes_the_ipfs_path_once() {
        let cid = "bafybeigdyrzt5sfp7udm7hu76uh7y26nf3efuylqabf3oclgtqy55fbzdi";
        let pin = PinResponse::new(cid, "http://my.dappnode/installer/public/");
        assert_eq!(pin.ipfs_path, format!("/ipfs/{cid}"));
        assert_eq!(
            pin.installer_link,
            format!("http://my.dappnode/installer/public/%2Fipfs%2F{cid}")
        );
    }

    #[test]
    fn errors_report_whether_an_operator_must_act() {
        let quota = ErrorResponse::new(Step::Capacity, "bundle exceeds 2 GiB");
        assert_eq!(
            serde_json::to_value(&quota).unwrap(),
            json!({ "step": "capacity", "message": "bundle exceeds 2 GiB", "operator_action": true })
        );
        assert!(!ErrorResponse::new(Step::Fetch, "timeout").operator_action);
        assert!(!ErrorResponse::new(Step::Authenticate, "expired").operator_action);
        assert!(ErrorResponse::new(Step::Authorize, "denied").operator_action);
        assert!(ErrorResponse::new(Step::Verify, "digest mismatch").operator_action);
    }

    #[test]
    fn requests_with_extra_fields_are_rejected() {
        let ok = json!({ "release_id": 1, "tag": "v1.0.0", "package": "p", "architecture": "linux/amd64" });
        assert!(serde_json::from_value::<PinRequest>(ok).is_ok());
        let with_repo = json!({ "release_id": 1, "tag": "v1.0.0", "package": "p", "architecture": "linux/amd64", "repository": "other/repo" });
        assert!(serde_json::from_value::<PinRequest>(with_repo).is_err());
    }

    #[test]
    fn status_response_is_flat() {
        let status = StatusResponse {
            release_id: 7,
            pin: PinResponse::new("bafy", "https://installer/"),
            files: vec![PinnedFile {
                name: "a.json".into(),
                size: 3,
                sha256: "ab".into(),
            }],
        };
        let value = serde_json::to_value(&status).unwrap();
        assert_eq!(
            serde_json::from_value::<StatusResponse>(value.clone()).unwrap(),
            status
        );
        assert_eq!(
            value,
            json!({
                "release_id": 7,
                "cid": "bafy",
                "ipfs_path": "/ipfs/bafy",
                "installer_link": "https://installer/%2Fipfs%2Fbafy",
                "files": [{ "name": "a.json", "size": 3, "sha256": "ab" }]
            })
        );
    }
}
