//! Hub resource metadata and protocol identifiers.

use serde::{Deserialize, Serialize};
use shaul_core::{Error, Resource, ResourceKind, Result};

/// Protocol identifier stored in [`ResourceKind::Custom`] for Hub resources.
pub const HUB_PROTOCOL: &str = "hub";

/// Metadata key holding the hub provider (`huggingface` or `modelscope`).
pub const META_PROVIDER: &str = "hub.provider";
/// Metadata key holding the repository identifier such as `org/name`.
pub const META_REPO: &str = "hub.repo";
/// Metadata key holding the repository type (`model` or `dataset`).
pub const META_REPO_TYPE: &str = "hub.repo_type";
/// Metadata key holding the requested revision.
pub const META_REVISION: &str = "hub.revision";

/// Hub service hosting a repository snapshot.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum HubProvider {
    /// Hugging Face, including compatible mirrors.
    HuggingFace,
    /// ModelScope.
    ModelScope,
}

impl HubProvider {
    /// Stable metadata value for this provider.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::HuggingFace => "huggingface",
            Self::ModelScope => "modelscope",
        }
    }

    fn from_metadata(value: &str) -> Option<Self> {
        match value {
            "huggingface" => Some(Self::HuggingFace),
            "modelscope" => Some(Self::ModelScope),
            _ => None,
        }
    }
}

/// Kind of repository hosted on a hub.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum HubRepoType {
    /// A model repository.
    Model,
    /// A dataset repository.
    Dataset,
}

impl HubRepoType {
    /// Stable metadata value for this repository type.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Model => "model",
            Self::Dataset => "dataset",
        }
    }

    fn from_metadata(value: &str) -> Option<Self> {
        match value {
            "model" => Some(Self::Model),
            "dataset" => Some(Self::Dataset),
            _ => None,
        }
    }
}

/// Hub identifying fields decoded from a resource's metadata.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct HubResourceSpec {
    pub(crate) provider: HubProvider,
    pub(crate) repo: String,
    pub(crate) repo_type: HubRepoType,
    pub(crate) revision: String,
}

impl HubResourceSpec {
    /// Decodes and validates the Hub metadata for `resource`.
    pub(crate) fn from_resource(resource: &Resource) -> Result<Self> {
        if !matches!(
            &resource.kind,
            ResourceKind::Custom { protocol } if protocol == HUB_PROTOCOL
        ) {
            return Err(Error::NoBackend(
                "HubBackend received a non-Hub resource".to_string(),
            ));
        }
        let provider_value = required(resource, META_PROVIDER)?;
        let provider = HubProvider::from_metadata(provider_value)
            .ok_or_else(|| invalid(format!("invalid {META_PROVIDER} value: {provider_value:?}")))?;
        let repo_type_value = required(resource, META_REPO_TYPE)?;
        let repo_type = HubRepoType::from_metadata(repo_type_value).ok_or_else(|| {
            invalid(format!(
                "invalid {META_REPO_TYPE} value: {repo_type_value:?}"
            ))
        })?;
        let repo = required(resource, META_REPO)?.to_string();
        if repo.trim().is_empty() {
            return Err(invalid(format!("{META_REPO} must not be empty")));
        }
        let revision = resource
            .metadata
            .get(META_REVISION)
            .map(String::as_str)
            .filter(|value| !value.trim().is_empty())
            .or_else(|| {
                resource
                    .revision
                    .as_deref()
                    .filter(|value| !value.trim().is_empty())
            })
            .unwrap_or("main")
            .to_string();
        Ok(Self {
            provider,
            repo,
            repo_type,
            revision,
        })
    }
}

fn required<'a>(resource: &'a Resource, key: &str) -> Result<&'a str> {
    resource
        .metadata
        .get(key)
        .map(String::as_str)
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| invalid(format!("missing metadata key {key}")))
}

fn invalid(message: String) -> Error {
    Error::Backend(format!("invalid Hub resource: {message}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn resource(metadata: BTreeMap<String, String>) -> Resource {
        Resource {
            kind: ResourceKind::Custom {
                protocol: HUB_PROTOCOL.to_string(),
            },
            name: "repo".to_string(),
            files: Vec::new(),
            request: Default::default(),
            checksum: None,
            revision: None,
            metadata,
        }
    }

    fn metadata() -> BTreeMap<String, String> {
        BTreeMap::from([
            (META_PROVIDER.to_string(), "huggingface".to_string()),
            (META_REPO.to_string(), "org/repo".to_string()),
            (META_REPO_TYPE.to_string(), "dataset".to_string()),
            (META_REVISION.to_string(), "dev".to_string()),
        ])
    }

    #[test]
    fn decodes_hub_metadata() {
        let spec = HubResourceSpec::from_resource(&resource(metadata())).unwrap();
        assert_eq!(spec.provider, HubProvider::HuggingFace);
        assert_eq!(spec.repo, "org/repo");
        assert_eq!(spec.repo_type, HubRepoType::Dataset);
        assert_eq!(spec.revision, "dev");
    }

    #[test]
    fn falls_back_to_the_resource_revision() {
        let mut metadata = metadata();
        metadata.remove(META_REVISION);
        let mut resource = resource(metadata);
        resource.revision = Some("v1".to_string());
        assert_eq!(
            HubResourceSpec::from_resource(&resource).unwrap().revision,
            "v1"
        );
    }

    #[test]
    fn rejects_missing_or_invalid_metadata() {
        let mut metadata = metadata();
        metadata.remove(META_PROVIDER);
        assert!(HubResourceSpec::from_resource(&resource(metadata)).is_err());

        let mut metadata = self::metadata();
        metadata.insert(META_REPO_TYPE.to_string(), "space".to_string());
        assert!(HubResourceSpec::from_resource(&resource(metadata)).is_err());

        let mut resource = resource(self::metadata());
        resource.kind = ResourceKind::Custom {
            protocol: "other".to_string(),
        };
        assert!(HubResourceSpec::from_resource(&resource).is_err());
    }
}
