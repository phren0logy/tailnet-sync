//! Probe-only receipt protocol. The stored note itself is the receipt.
use anyhow::{Result, ensure};
use std::io::Write;
use std::path::Path;

pub fn commit(dir: &Path, sender: &str, frame: &[u8]) -> Result<bool> {
    let note = std::str::from_utf8(frame)?;
    let id = note.strip_prefix("note-v1 ").unwrap_or("");
    ensure!(
        id.len() == 32 && id.bytes().all(|c| c.is_ascii_hexdigit()),
        "invalid note ID"
    );
    let path = dir.join(id);
    let record = serde_json::to_vec(&(sender, note))?;
    let mut file = tempfile::NamedTempFile::new_in(dir)?;
    file.write_all(&record)?;
    file.as_file().sync_all()?;
    let fresh = match file.persist_noclobber(&path) {
        Ok(_) => true,
        Err(e) if e.error.kind() == std::io::ErrorKind::AlreadyExists => {
            ensure!(std::fs::read(path)? == record, "conflicting receipt");
            false
        }
        Err(e) => return Err(e.into()),
    };
    #[cfg(unix)]
    std::fs::File::open(dir)?.sync_all()?;
    Ok(fresh)
}

#[test]
fn retry_after_lost_ack_is_idempotent() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let frame = b"note-v1 0123456789abcdef0123456789abcdef";
    assert!(commit(dir.path(), "phone", frame)?);
    // Drop the acknowledgement and retry with only on-disk state.
    assert!(!commit(dir.path(), "phone", frame)?);
    assert!(commit(dir.path(), "other", frame).is_err());
    assert!(commit(dir.path(), "phone", b"note-v1 ../bad").is_err());
    assert_eq!(dir.path().read_dir()?.count(), 1);
    Ok(())
}
