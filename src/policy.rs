//! Local state for one application's sync. Only a missing file gets defaults.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::fs;
use std::io::ErrorKind as IoKind;
use std::path::Path;

use anyhow::Context;
use serde::Deserialize;
use serde::Deserializer;
use serde::Serialize;
use serde::de::Error as _;
use serde::de::MapAccess;
use serde::de::Visitor;
use tempfile::NamedTempFile;

use crate::Device;
use crate::error::Error;
use crate::error::ErrorKind;
use crate::error::Kind;
use crate::error::Result;
use crate::error::require;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
/// One app's sync settings, stored as JSON. The default is sync on, not yet
/// pinned to a tailnet, nothing excluded.
pub struct Policy {
    /// Master switch for this app's sync.
    pub enabled: bool,
    /// The stable tailnet ID sync is pinned to; `None` until the first pin.
    // Require an explicit null for an unpinned policy. Serde normally treats
    // a missing Option as None, which could silently drop the network pin.
    #[serde(deserialize_with = "Option::deserialize")]
    pub tailnet: Option<String>,
    /// Device IDs that must never sync with this app.
    pub excluded: BTreeSet<String>,
    /// Last successful sync by ID, in Unix seconds.
    #[serde(deserialize_with = "unique_times")]
    pub last_sync: BTreeMap<String, u64>,
    /// The last display name seen for a device ID, so status can name a
    /// device that is offline or gone. Display only, never identity.
    /// Written only when not empty, so files without names stay readable
    /// by 0.1 builds.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub names: BTreeMap<String, String>,
}

impl Default for Policy {
    fn default() -> Self {
        Self {
            enabled: true,
            tailnet: None,
            excluded: BTreeSet::new(),
            last_sync: BTreeMap::new(),
            names: BTreeMap::new(),
        }
    }
}

impl Policy {
    /// Read the policy. A missing file gives the default; any other problem
    /// (malformed JSON, unknown fields, a symlink) is a
    /// [`PolicyRead`](ErrorKind::PolicyRead) error, never a reset.
    pub fn load(path: &Path) -> Result<Self> {
        Self::read(path).or_kind(ErrorKind::PolicyRead)
    }

    fn read(path: &Path) -> anyhow::Result<Self> {
        match fs::symlink_metadata(path) {
            Err(error) if error.kind() == IoKind::NotFound => return Ok(Self::default()),
            metadata => anyhow::ensure!(metadata?.is_file(), "expected a regular policy file"),
        }
        let json = fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
        // Derived struct deserializers also accept positional arrays.
        anyhow::ensure!(
            json.trim_start().starts_with('{'),
            "expected a policy object"
        );
        let policy: Self =
            serde_json::from_str(&json).with_context(|| format!("parse {}", path.display()))?;
        policy.validate()?;
        Ok(policy)
    }

    /// Write atomically without locking. Only `update` calls this.
    fn save(&self, path: &Path) -> anyhow::Result<()> {
        self.validate()?;
        let dir = parent(path)?;
        fs::create_dir_all(dir)?;
        // Same-directory rename keeps readers from seeing partial writes.
        // NamedTempFile creates a private (0600 on Unix) file.
        let mut file = NamedTempFile::new_in(dir)?;
        serde_json::to_writer_pretty(&mut file, self)?;
        file.as_file().sync_all()?;
        replace(file, path).with_context(|| format!("replace {}", path.display()))?;
        #[cfg(unix)]
        fs::File::open(dir)?.sync_all()?;
        Ok(())
    }

    /// Load, change and save under an exclusive lock on `<path>.lock`.
    ///
    /// Use this for every write. Two processes doing their own load and
    /// save can otherwise lose an update, for example a `last_sync` write
    /// silently undoing an exclusion the user just added. Nothing is written
    /// if `f` fails or leaves the policy unchanged. Readers need no lock.
    ///
    /// The closure keeps its own error type; this crate's failures reach it
    /// through `From<Error>`, so `anyhow` closures work unchanged. A closure
    /// whose only return is `Ok(..)` may need its error type spelled out,
    /// such as `Ok::<_, anyhow::Error>(())`.
    ///
    /// Do not call `update` for the same path inside `f`: the lock is not
    /// re-entrant, so the inner call waits forever.
    pub fn update<T, E>(
        path: &Path,
        f: impl FnOnce(&mut Self) -> std::result::Result<T, E>,
    ) -> std::result::Result<T, E>
    where
        E: From<Error>,
    {
        let _lock = lock(path).or_kind(ErrorKind::PolicyWrite)?;
        let before = Self::load(path)?;
        let mut policy = before.clone();
        let value = f(&mut policy)?;
        if policy != before || fs::symlink_metadata(path).is_err() {
            policy.save(path).or_kind(ErrorKind::PolicyWrite)?;
        }
        Ok(value)
    }

    /// Pin sync to `tailnet` on first use. Fails with
    /// [`SyncOff`](ErrorKind::SyncOff) if sync is off, or
    /// [`TailnetChanged`](ErrorKind::TailnetChanged) if already pinned to a
    /// different tailnet, for example after an account switch.
    pub fn pin(&mut self, tailnet: &str) -> Result<()> {
        require!(self.enabled, SyncOff, "sync is off");
        require!(valid_name(tailnet), InvalidArgument, "invalid tailnet");
        match &self.tailnet {
            Some(current) => require!(
                current == tailnet,
                TailnetChanged,
                "sync is pinned to a different tailnet"
            ),
            None => self.tailnet = Some(tailnet.to_owned()),
        }
        Ok(())
    }

    /// Whether sync is on, pinned to `tailnet`, and `id` is not excluded.
    #[must_use]
    pub fn allows(&self, tailnet: &str, id: &str) -> bool {
        self.check(tailnet, id).is_ok()
    }

    /// Like [`allows`](Self::allows), but says why not: `SyncOff`,
    /// `NotPinned`, `TailnetChanged` or `Excluded`.
    pub fn check(&self, tailnet: &str, id: &str) -> Result<()> {
        require!(self.enabled, SyncOff, "sync is off");
        require!(
            valid_name(tailnet) && valid_name(id),
            InvalidArgument,
            "invalid tailnet or device ID"
        );
        match &self.tailnet {
            None => require!(false, NotPinned, "sync is not pinned to a tailnet"),
            Some(pinned) => require!(
                pinned == tailnet,
                TailnetChanged,
                "sync is pinned to a different tailnet"
            ),
        }
        require!(
            !self.excluded.contains(id),
            Excluded,
            "sync paused: device excluded"
        );
        Ok(())
    }

    /// Exclude a device and remember its name for status.
    pub fn exclude(&mut self, device: &Device) {
        self.excluded.insert(device.id.clone());
        self.names.insert(device.id.clone(), device.name.clone());
    }

    /// Allow an excluded device again. Returns whether it was excluded.
    pub fn include(&mut self, id: &str) -> bool {
        self.excluded.remove(id)
    }

    /// Record a sync both ends committed, at `when` (Unix seconds), and
    /// remember the device's name for status.
    pub fn record_sync(&mut self, device: &Device, when: u64) {
        self.last_sync.insert(device.id.clone(), when);
        self.names.insert(device.id.clone(), device.name.clone());
    }

    fn validate(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.tailnet.as_deref().is_none_or(valid_name),
            "invalid tailnet"
        );
        anyhow::ensure!(
            self.excluded
                .iter()
                .chain(self.last_sync.keys())
                .chain(self.names.keys())
                .chain(self.names.values())
                .all(|id| valid_name(id)),
            "invalid sync ID"
        );
        Ok(())
    }
}

/// Hold an exclusive lock on `<path>.lock` until the file is dropped.
fn lock(path: &Path) -> anyhow::Result<fs::File> {
    let dir = parent(path)?;
    let name = path.file_name().context("missing policy file name")?;
    fs::create_dir_all(dir)?;
    let mut lock_name = name.to_owned();
    lock_name.push(".lock");
    let mut options = fs::OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let lock = options
        .open(dir.join(lock_name))
        .context("open policy lock")?;
    lock.lock().context("lock policy")?;
    Ok(lock)
}

/// The directory that holds `path`. A bare file name means the current
/// directory; Rust reports its parent as an empty path, which cannot be
/// opened for the directory sync.
fn parent(path: &Path) -> anyhow::Result<&Path> {
    let dir = path.parent().context("missing policy directory")?;
    Ok(if dir.as_os_str().is_empty() {
        Path::new(".")
    } else {
        dir
    })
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

/// Rename the temporary file over `path`.
#[cfg(not(windows))]
fn replace(file: NamedTempFile, path: &Path) -> std::io::Result<()> {
    file.persist(path).map(drop).map_err(|e| e.error)
}

/// Rename the temporary file over `path`, retrying for up to two seconds.
/// Windows refuses to replace a file while any process has it open, such as
/// a reader in `Policy::load` or a virus scanner, so a single attempt
/// fails often under normal use.
#[cfg(windows)]
fn replace(mut file: NamedTempFile, path: &Path) -> std::io::Result<()> {
    let end = std::time::Instant::now() + std::time::Duration::from_secs(2);
    let mut wait = std::time::Duration::from_millis(2);
    loop {
        match file.persist(path) {
            Ok(_) => return Ok(()),
            Err(e) => {
                // 5 is access denied and 32 a sharing violation.
                let busy = matches!(e.error.raw_os_error(), Some(5 | 32));
                if !busy || std::time::Instant::now() >= end {
                    return Err(e.error);
                }
                file = e.file;
                std::thread::sleep(wait);
                wait = (wait * 2).min(std::time::Duration::from_millis(50));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    type Result<T> = anyhow::Result<T>;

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
    fn checks_say_why_sync_is_paused() -> Result<()> {
        let mut policy = Policy::default();
        let kind = |p: &Policy, tailnet: &str| p.check(tailnet, "a").unwrap_err().kind();
        assert_eq!(kind(&policy, "home"), ErrorKind::NotPinned);
        policy.pin("home")?;
        assert_eq!(kind(&policy, "work"), ErrorKind::TailnetChanged);
        assert_eq!(
            policy.pin("work").unwrap_err().kind(),
            ErrorKind::TailnetChanged
        );
        let device = Device::new("a", "laptop", [100, 64, 0, 2].into(), true);
        policy.exclude(&device);
        assert_eq!(kind(&policy, "home"), ErrorKind::Excluded);
        assert_eq!(policy.names["a"], "laptop");
        assert!(policy.include("a"));
        assert!(!policy.include("a"));
        policy.check("home", "a")?;
        policy.record_sync(&device, 9);
        assert_eq!(policy.last_sync["a"], 9);
        policy.enabled = false;
        assert_eq!(kind(&policy, "home"), ErrorKind::SyncOff);
        assert_eq!(policy.pin("home").unwrap_err().kind(), ErrorKind::SyncOff);
        Ok(())
    }

    #[test]
    fn update_closures_keep_their_own_error_type() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("policy.json");
        // A typed pin infers this crate's error.
        Policy::update(&path, |p| p.pin("home"))?;
        // anyhow closures work as before.
        let refused = Policy::update(&path, |p| {
            anyhow::ensure!(p.allows("home", "a"), "sync paused");
            p.enabled = false;
            Ok(())
        });
        assert!(refused.is_ok());
        let error = Policy::update(&path, |p| {
            p.check("home", "a")?;
            Ok::<_, anyhow::Error>(())
        })
        .unwrap_err();
        assert_eq!(
            error.downcast_ref::<Error>().unwrap().kind(),
            ErrorKind::SyncOff
        );
        // The crate's own failures reach the closure's error type.
        fs::write(&path, "{")?;
        let error = Policy::update(&path, |_| Ok::<_, anyhow::Error>(())).unwrap_err();
        assert_eq!(
            error.downcast_ref::<Error>().unwrap().kind(),
            ErrorKind::PolicyRead
        );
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

    #[test]
    fn names_from_a_later_build_load_and_survive_updates() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("policy.json");
        // What a 0.2 build writes after excluding a device.
        fs::write(
            &path,
            r#"{"enabled":true,"tailnet":"home","excluded":["a"],"last_sync":{"b":5},
                "names":{"a":"laptop","b":"desktop"}}"#,
        )?;
        let policy = Policy::load(&path)?;
        assert_eq!(policy.names["a"], "laptop");
        Policy::update(&path, |p| {
            p.last_sync.insert("b".into(), 6);
            Ok::<_, anyhow::Error>(())
        })?;
        let policy = Policy::load(&path)?;
        assert_eq!(policy.names.len(), 2);
        assert_eq!(policy.last_sync["b"], 6);
        // A policy without names is written exactly as before.
        let plain = dir.path().join("plain.json");
        Policy::update(&plain, |p| p.pin("home"))?;
        assert!(!fs::read_to_string(&plain)?.contains("names"));
        for json in [
            r#"{"enabled":true,"tailnet":null,"excluded":[],"last_sync":{},"names":{"a":""}}"#,
            r#"{"enabled":true,"tailnet":null,"excluded":[],"last_sync":{},"names":[]}"#,
        ] {
            fs::write(&path, json)?;
            assert!(Policy::load(&path).is_err(), "{json}");
        }
        Ok(())
    }

    #[test]
    fn bare_file_name_uses_the_current_directory() -> Result<()> {
        assert_eq!(parent(Path::new("policy.json"))?, Path::new("."));
        assert_eq!(parent(Path::new("app/policy.json"))?, Path::new("app"));
        assert!(parent(Path::new("/")).is_err());
        Ok(())
    }

    #[test]
    fn concurrent_updates_never_lose_an_exclusion() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("app/policy.json");
        Policy::update(&path, |p| p.pin("home"))?;
        std::thread::scope(|s| {
            for n in 0..16 {
                let path = &path;
                s.spawn(move || {
                    Policy::update(path, |p| {
                        let before = p.clone();
                        std::thread::yield_now();
                        p.excluded.insert(format!("device-{n}"));
                        p.last_sync.insert(format!("peer-{n}"), n);
                        assert_eq!(p.excluded.len(), before.excluded.len() + 1);
                        Ok::<_, anyhow::Error>(())
                    })
                    .unwrap();
                });
            }
        });
        let policy = Policy::load(&path)?;
        assert_eq!(policy.excluded.len(), 16);
        assert_eq!(policy.last_sync.len(), 16);
        Ok(())
    }

    #[test]
    fn updates_succeed_while_another_process_reads() -> Result<()> {
        // On Windows a reader holding the file open makes a replace fail
        // with "access denied"; updates must wait it out, not drop the change.
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("policy.json");
        Policy::update(&path, |p| p.pin("home"))?;
        let done = std::sync::atomic::AtomicBool::new(false);
        std::thread::scope(|s| -> Result<()> {
            s.spawn(|| {
                while !done.load(std::sync::atomic::Ordering::Relaxed) {
                    let _ = fs::read(&path);
                }
            });
            let result = (0..300).try_for_each(|n| {
                Policy::update(&path, |p| {
                    p.excluded.insert(format!("device-{n}"));
                    Ok(())
                })
            });
            done.store(true, std::sync::atomic::Ordering::Relaxed);
            result
        })?;
        assert_eq!(Policy::load(&path)?.excluded.len(), 300);
        Ok(())
    }

    #[test]
    fn failed_or_empty_update_writes_nothing() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("policy.json");
        assert!(
            Policy::update(&path, |p| -> Result<()> {
                p.enabled = false;
                anyhow::bail!("stop")
            })
            .is_err()
        );
        assert!(!path.exists());
        // A first run with no change still records the defaults.
        assert_eq!(Policy::update(&path, |_| Ok::<_, anyhow::Error>(7))?, 7);
        assert_eq!(Policy::load(&path)?, Policy::default());
        let invalid = Policy::update(&path, |p| {
            p.excluded.insert(" ".into());
            Ok::<_, Error>(())
        });
        assert_eq!(invalid.unwrap_err().kind(), ErrorKind::PolicyWrite);
        assert_eq!(Policy::load(&path)?, Policy::default());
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
