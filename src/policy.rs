//! Local state for one application's sync. Only a missing file gets defaults.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::fs;
use std::io::ErrorKind;
use std::path::Path;

use anyhow::Context;
use anyhow::Result;
use anyhow::ensure;
use serde::Deserialize;
use serde::Deserializer;
use serde::Serialize;
use serde::de::Error;
use serde::de::MapAccess;
use serde::de::Visitor;
use tempfile::NamedTempFile;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Policy {
    pub enabled: bool,
    // Require an explicit null for an unpinned policy. Serde normally treats
    // a missing Option as None, which could silently drop the network pin.
    #[serde(deserialize_with = "Option::deserialize")]
    pub tailnet: Option<String>,
    pub excluded: BTreeSet<String>,
    /// Last successful sync by ID, in Unix seconds.
    #[serde(deserialize_with = "unique_times")]
    pub last_sync: BTreeMap<String, u64>,
}

impl Default for Policy {
    fn default() -> Self {
        Self {
            enabled: true,
            tailnet: None,
            excluded: BTreeSet::new(),
            last_sync: BTreeMap::new(),
        }
    }
}

impl Policy {
    pub fn load(path: &Path) -> Result<Self> {
        match fs::symlink_metadata(path) {
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Self::default()),
            metadata => ensure!(metadata?.is_file(), "expected a regular policy file"),
        }
        let json = fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
        // Derived struct deserializers also accept positional arrays.
        ensure!(
            json.trim_start().starts_with('{'),
            "expected a policy object"
        );
        let policy: Self =
            serde_json::from_str(&json).with_context(|| format!("parse {}", path.display()))?;
        policy.validate()?;
        Ok(policy)
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        self.validate()?;
        let dir = path.parent().context("missing policy directory")?;
        fs::create_dir_all(dir)?;
        // Same-directory rename keeps readers from seeing partial writes.
        // NamedTempFile creates a private (0600 on Unix) file.
        let mut file = NamedTempFile::new_in(dir)?;
        serde_json::to_writer_pretty(&mut file, self)?;
        file.as_file().sync_all()?;
        file.persist(path)
            .with_context(|| format!("replace {}", path.display()))?;
        #[cfg(unix)]
        fs::File::open(dir)?.sync_all()?;
        Ok(())
    }

    pub fn pin(&mut self, tailnet: &str) -> Result<()> {
        ensure!(self.enabled, "sync is disabled");
        ensure!(valid_name(tailnet), "invalid tailnet");
        match &self.tailnet {
            Some(current) => ensure!(current == tailnet, "sync is pinned to a different tailnet"),
            None => self.tailnet = Some(tailnet.to_owned()),
        }
        Ok(())
    }

    #[must_use]
    pub fn allows(&self, tailnet: &str, id: &str) -> bool {
        self.enabled
            && valid_name(tailnet)
            && self.tailnet.as_deref() == Some(tailnet)
            && valid_name(id)
            && !self.excluded.contains(id)
    }

    fn validate(&self) -> Result<()> {
        ensure!(
            self.tailnet.as_deref().is_none_or(valid_name),
            "invalid tailnet"
        );
        ensure!(
            self.excluded
                .iter()
                .chain(self.last_sync.keys())
                .all(|id| valid_name(id)),
            "invalid sync ID"
        );
        Ok(())
    }
}

fn valid_name(value: &str) -> bool {
    !value.is_empty() && value.trim() == value && !value.contains(char::is_control)
}

// BTreeMap normally keeps the last value for duplicate JSON keys.
fn unique_times<'de, D: Deserializer<'de>>(de: D) -> Result<BTreeMap<String, u64>, D::Error> {
    struct Times;
    impl<'de> Visitor<'de> for Times {
        type Value = BTreeMap<String, u64>;

        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("one timestamp per sync ID")
        }

        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
            let mut times = BTreeMap::new();
            while let Some((id, time)) = map.next_entry()? {
                if times.insert(id, time).is_some() {
                    return Err(A::Error::custom("duplicate sync ID"));
                }
            }
            Ok(times)
        }
    }
    de.deserialize_map(Times)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pin_and_exclusions_are_enforced() -> Result<()> {
        let mut policy = Policy::default();
        assert!(!policy.allows("home", "a"));
        assert!(policy.pin(" ").is_err());
        policy.pin("home")?;
        policy.pin("home")?;
        assert!(policy.pin("work").is_err());
        assert!(!policy.allows("work", "a"));
        assert!(policy.allows("home", "a"));
        policy.excluded.insert("a".into());
        assert!(!policy.allows("home", "a"));
        assert!(policy.allows("home", "b"));
        policy.enabled = false;
        assert!(policy.pin("home").is_err());
        assert!(!policy.allows("home", "b"));
        Ok(())
    }

    #[test]
    fn private_round_trip_and_replacement() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("app/policy.json");
        let mut policy = Policy::load(&path)?;
        assert_eq!(policy, Policy::default());
        policy.save(&path)?;
        assert_eq!(Policy::load(&path)?, policy);
        policy.pin("home")?;
        policy.excluded.insert("a".into());
        policy.last_sync.insert("b".into(), 123);
        policy.enabled = false;
        policy.save(&path)?;
        assert_eq!(Policy::load(&path)?, policy);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(fs::metadata(&path)?.permissions().mode() & 0o077, 0);
        }
        policy.tailnet = Some(String::new());
        assert!(policy.save(&path).is_err());
        assert_eq!(Policy::load(&path)?.tailnet.as_deref(), Some("home"));
        Ok(())
    }

    #[test]
    fn malformed_state_never_defaults() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("policy.json");
        assert!(Policy::load(dir.path()).is_err());
        for json in [
            "{",
            "{}",
            "[true,null,[],{}]",
            r#"{"enabled":true,"excluded":[],"last_sync":{}}"#,
            r#"{"enabled":true,"tailnet":"","excluded":[],"last_sync":{}}"#,
            r#"{"enabled":true,"tailnet":null,"excluded":[],"last_sync":{},"extra":1}"#,
            r#"{"enabled":true,"enabled":false,"tailnet":null,"excluded":[],"last_sync":{}}"#,
            r#"{"enabled":true,"tailnet":"home","excluded":[],"last_sync":{"a":1,"a":2}}"#,
        ] {
            fs::write(&path, json)?;
            assert!(Policy::load(&path).is_err(), "{json}");
        }
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn dangling_link_is_not_first_run() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("policy.json");
        std::os::unix::fs::symlink("missing", &path)?;
        assert!(Policy::load(&path).is_err());
        Ok(())
    }
}
