//! The names controllers gave the Mac's entity and its descriptors, kept
//! over restarts (AVB Core §5.1), as avb-endpointd keeps its entities' on
//! Linux: in a file of the entity's own, which every app running it reads.

use std::path::Path;

use serde::{Deserialize, Serialize};

/// The names that differ from those the entity gives itself.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct Names {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) entity: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) group: Option<String>,
    #[serde(rename = "descriptor", skip_serializing_if = "Vec::is_empty")]
    pub(crate) descriptors: Vec<Name>,
}

/// A descriptor's name, by its type's number and its index.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Name {
    #[serde(rename = "type")]
    pub(crate) descriptor_type: u16,
    pub(crate) index: u16,
    pub(crate) name: String,
}

impl Names {
    /// Those kept in the file at `path`: none where it isn't there or
    /// can't be read, which is said.
    pub(crate) fn load(path: &Path) -> Names {
        match avb_endpointd::store::load(path) {
            Ok(names) => names,
            Err(error) => {
                if !error.is_missing() {
                    eprintln!("plaa: {}: {error}", path.display());
                }
                Names::default()
            }
        }
    }

    pub(crate) fn save(&self, path: &Path) {
        if let Err(error) = avb_endpointd::store::save(path, self) {
            eprintln!("plaa: {}: {error}", path.display());
        }
    }

    /// The name kept for a descriptor.
    pub(crate) fn of(&self, descriptor_type: u16, index: u16) -> Option<&str> {
        self.descriptors
            .iter()
            .find(|kept| (kept.descriptor_type, kept.index) == (descriptor_type, index))
            .map(|kept| kept.name.as_str())
    }
}

/// Where the names of the entity `entity_id` are kept, among the user's
/// application files.
#[cfg(target_os = "macos")]
pub(crate) fn path(entity_id: atdecc::EntityId) -> Option<std::path::PathBuf> {
    let home = std::env::var_os("HOME").map(std::path::PathBuf::from)?;
    home.is_absolute().then(|| {
        home.join("Library/Application Support/avb-media")
            .join(format!("entity-{:016x}.toml", entity_id.0))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_come_back_from_their_file() {
        let folder = std::env::temp_dir().join(format!("avb-media-names-{}", std::process::id()));
        let path = folder.join("entity.toml");
        assert_eq!(Names::load(&path), Names::default());
        let names = Names {
            entity: Some("Studio \"A\"\n".into()),
            group: None,
            descriptors: vec![Name {
                descriptor_type: 5,
                index: 1,
                name: String::new(),
            }],
        };
        names.save(&path);
        assert_eq!(Names::load(&path), names);
        assert_eq!(names.of(5, 1), Some(""));
        assert_eq!(names.of(6, 1), None);
        let _ = std::fs::remove_dir_all(folder);
    }
}
