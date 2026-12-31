use std::collections::BTreeMap;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

const STATE_FILE: &str = "state.json";
const STATE_TMP_FILE: &str = "state.json.tmp";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PrStatus {
    Merged,
    AgentSucceeded,
    Escalated,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PrRecord {
    pub status: PrStatus,
    /// The PR head this record is about; after a successful push, the pushed commit.
    pub head_oid: String,
    /// Agent attempts used in this episode.
    pub attempts: u32,
    pub last_error: Option<String>,
    /// Unix seconds.
    pub updated_at: u64,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct StateFile {
    #[serde(default)]
    prs: BTreeMap<String, PrRecord>,
}

#[derive(Debug)]
pub struct StateStore {
    state_dir: PathBuf,
    state: StateFile,
}

impl StateStore {
    pub fn open(state_dir: &Path) -> Result<StateStore> {
        fs::create_dir_all(state_dir)
            .with_context(|| format!("failed to create state directory {}", state_dir.display()))?;
        let path = state_dir.join(STATE_FILE);
        let prs = match fs::read_to_string(&path) {
            Ok(text) => {
                let file: StateFile = serde_json::from_str(&text)
                    .with_context(|| format!("failed to parse state file {}", path.display()))?;
                file.prs
            }
            Err(err) if err.kind() == ErrorKind::NotFound => BTreeMap::new(),
            Err(err) => {
                return Err(err)
                    .with_context(|| format!("failed to read state file {}", path.display()));
            }
        };
        Ok(StateStore {
            state_dir: state_dir.to_path_buf(),
            state: StateFile { prs },
        })
    }

    pub fn get(&self, key: &str) -> Option<&PrRecord> {
        self.state.prs.get(key)
    }

    pub fn set(&mut self, key: &str, record: PrRecord) -> Result<()> {
        self.state.prs.insert(key.to_string(), record);
        self.save()
    }

    pub fn state_dir(&self) -> &Path {
        &self.state_dir
    }

    pub fn work_dir(&self) -> PathBuf {
        self.state_dir.join("work")
    }

    fn save(&self) -> Result<()> {
        let dest = self.state_dir.join(STATE_FILE);
        let tmp = self.state_dir.join(STATE_TMP_FILE);
        let mut text =
            serde_json::to_string_pretty(&self.state).context("failed to serialize state")?;
        text.push('\n');
        fs::write(&tmp, text)
            .with_context(|| format!("failed to write state file {}", tmp.display()))?;
        fs::rename(&tmp, &dest)
            .with_context(|| format!("failed to replace state file {}", dest.display()))?;
        Ok(())
    }
}

/// Current unix time in seconds.
pub fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

/// Removes every entry inside `work_root` and returns how many top-level entries
/// were removed. A missing directory returns zero. The caller only calls this
/// when no job is running.
pub fn sweep_work_dir(work_root: &Path) -> Result<usize> {
    let entries = match fs::read_dir(work_root) {
        Ok(entries) => entries,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(0),
        Err(err) => {
            return Err(err)
                .with_context(|| format!("failed to read work directory {}", work_root.display()));
        }
    };

    let mut removed = 0;
    for entry in entries {
        let entry =
            entry.with_context(|| format!("failed to read entry in {}", work_root.display()))?;
        let path = entry.path();
        let file_type = entry
            .file_type()
            .with_context(|| format!("failed to inspect {}", path.display()))?;
        if file_type.is_dir() {
            fs::remove_dir_all(&path)
                .with_context(|| format!("failed to remove directory {}", path.display()))?;
        } else {
            fs::remove_file(&path)
                .with_context(|| format!("failed to remove file {}", path.display()))?;
        }
        removed += 1;
    }
    Ok(removed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;
    use tempfile::tempdir;

    fn record(
        status: PrStatus,
        head_oid: &str,
        attempts: u32,
        last_error: Option<&str>,
    ) -> PrRecord {
        PrRecord {
            status,
            head_oid: head_oid.to_string(),
            attempts,
            last_error: last_error.map(str::to_string),
            updated_at: 1_700_000_000,
        }
    }

    #[test]
    fn open_creates_state_dir_and_starts_empty() {
        let dir = tempdir().unwrap();
        let state_dir = dir.path().join("nested/state");
        let store = StateStore::open(&state_dir).unwrap();
        assert!(state_dir.is_dir());
        assert_eq!(store.state_dir(), state_dir.as_path());
        assert_eq!(store.work_dir(), state_dir.join("work"));
        assert!(!state_dir.join("state.json").exists());
        assert_eq!(store.get("owner/repo#1"), None);
    }

    #[test]
    fn set_saves_and_reopen_loads_records() {
        let dir = tempdir().unwrap();
        let state_dir = dir.path().join("state");
        let mut store = StateStore::open(&state_dir).unwrap();

        let merged = record(PrStatus::Merged, "aaa111", 0, None);
        let succeeded = record(PrStatus::AgentSucceeded, "bbb222", 2, None);
        let escalated = record(
            PrStatus::Escalated,
            "ccc333",
            2,
            Some("tests still failing"),
        );
        store.set("owner/repo#1", merged.clone()).unwrap();
        store.set("owner/repo#2", succeeded.clone()).unwrap();
        store.set("owner/repo#3", escalated.clone()).unwrap();

        assert_eq!(store.get("owner/repo#1"), Some(&merged));
        assert_eq!(store.get("owner/repo#2"), Some(&succeeded));
        assert_eq!(store.get("owner/repo#3"), Some(&escalated));
        assert_eq!(store.get("missing#9"), None);

        assert!(state_dir.join("state.json").is_file());
        assert!(!state_dir.join("state.json.tmp").exists());

        let reopened = StateStore::open(&state_dir).unwrap();
        assert_eq!(reopened.get("owner/repo#1"), Some(&merged));
        assert_eq!(reopened.get("owner/repo#2"), Some(&succeeded));
        assert_eq!(reopened.get("owner/repo#3"), Some(&escalated));
    }

    #[test]
    fn state_file_uses_expected_json_shape() {
        let dir = tempdir().unwrap();
        let state_dir = dir.path().join("state");
        let mut store = StateStore::open(&state_dir).unwrap();
        store
            .set(
                "owner/repo#7",
                record(PrStatus::AgentSucceeded, "deadbeef", 1, None),
            )
            .unwrap();
        store
            .set(
                "owner/repo#8",
                record(PrStatus::Escalated, "cafebabe", 2, Some("no commit")),
            )
            .unwrap();
        store
            .set(
                "owner/repo#9",
                record(PrStatus::Merged, "feedface", 0, None),
            )
            .unwrap();

        let text = fs::read_to_string(state_dir.join("state.json")).unwrap();
        let value: Value = serde_json::from_str(&text).unwrap();
        let prs = value.get("prs").unwrap().as_object().unwrap();
        assert_eq!(prs.len(), 3);

        let entry = &prs["owner/repo#7"];
        assert_eq!(entry["status"], "agent_succeeded");
        assert_eq!(entry["head_oid"], "deadbeef");
        assert_eq!(entry["attempts"], 1);
        assert!(entry["last_error"].is_null());
        assert_eq!(entry["updated_at"], 1_700_000_000_u64);

        assert_eq!(prs["owner/repo#8"]["status"], "escalated");
        assert_eq!(prs["owner/repo#8"]["last_error"], "no commit");
        assert_eq!(prs["owner/repo#9"]["status"], "merged");
    }

    #[test]
    fn open_loads_hand_written_state_file() {
        let dir = tempdir().unwrap();
        let state_dir = dir.path().join("state");
        fs::create_dir_all(&state_dir).unwrap();
        fs::write(
            state_dir.join("state.json"),
            r#"{"prs":{"owner/repo#5":{"status":"escalated","head_oid":"abc","attempts":2,"last_error":"boom","updated_at":42}}}"#,
        )
        .unwrap();

        let store = StateStore::open(&state_dir).unwrap();
        assert_eq!(
            store.get("owner/repo#5"),
            Some(&PrRecord {
                status: PrStatus::Escalated,
                head_oid: "abc".to_string(),
                attempts: 2,
                last_error: Some("boom".to_string()),
                updated_at: 42,
            })
        );

        // A state file without "prs" is treated as empty.
        fs::write(state_dir.join("state.json"), "{}").unwrap();
        let store = StateStore::open(&state_dir).unwrap();
        assert_eq!(store.get("owner/repo#5"), None);
    }

    #[test]
    fn open_rejects_invalid_state_file() {
        let dir = tempdir().unwrap();
        let state_dir = dir.path().join("state");
        fs::create_dir_all(&state_dir).unwrap();
        fs::write(state_dir.join("state.json"), "not json").unwrap();

        let err = StateStore::open(&state_dir).unwrap_err();
        let message = format!("{err:#}");
        assert!(message.contains("failed to parse state file"), "{message}");
        assert!(message.contains("state.json"), "{message}");

        fs::write(
            state_dir.join("state.json"),
            r#"{"prs":{"owner/repo#1":{"status":"bogus","head_oid":"a","attempts":1,"last_error":null,"updated_at":0}}}"#,
        )
        .unwrap();
        let err = StateStore::open(&state_dir).unwrap_err();
        let message = format!("{err:#}");
        assert!(message.contains("failed to parse state file"), "{message}");
        assert!(message.contains("bogus"), "{message}");
    }

    #[test]
    fn open_errors_when_state_dir_is_a_file() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("state");
        fs::write(&path, "not a directory").unwrap();
        let err = StateStore::open(&path).unwrap_err();
        let message = format!("{err:#}");
        assert!(
            message.contains("failed to create state directory"),
            "{message}"
        );
    }

    #[test]
    fn set_overwrites_record_for_same_key() {
        let dir = tempdir().unwrap();
        let state_dir = dir.path().join("state");
        let mut store = StateStore::open(&state_dir).unwrap();

        store
            .set(
                "owner/repo#1",
                record(PrStatus::AgentSucceeded, "aaa", 1, None),
            )
            .unwrap();
        let second = record(PrStatus::Escalated, "bbb", 2, Some("gave up"));
        store.set("owner/repo#1", second.clone()).unwrap();

        assert_eq!(store.get("owner/repo#1"), Some(&second));
        let reopened = StateStore::open(&state_dir).unwrap();
        assert_eq!(reopened.get("owner/repo#1"), Some(&second));
        let value: Value =
            serde_json::from_str(&fs::read_to_string(state_dir.join("state.json")).unwrap())
                .unwrap();
        assert_eq!(value["prs"].as_object().unwrap().len(), 1);
    }

    #[test]
    fn sweep_removes_every_entry_and_counts_top_level_items() {
        let dir = tempdir().unwrap();
        let work_root = dir.path().join("work");
        fs::create_dir_all(work_root.join("clone-a/.git")).unwrap();
        fs::write(work_root.join("clone-a/file.txt"), "data").unwrap();
        fs::write(work_root.join("loose-file"), "data").unwrap();
        fs::create_dir_all(work_root.join("empty-dir")).unwrap();

        let outside = dir.path().join("outside");
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("keep.txt"), "keep").unwrap();
        std::os::unix::fs::symlink(&outside, work_root.join("link")).unwrap();

        let removed = sweep_work_dir(&work_root).unwrap();
        assert_eq!(removed, 4);
        assert!(work_root.is_dir());
        assert_eq!(fs::read_dir(&work_root).unwrap().count(), 0);
        // Symlink targets outside the work root are left alone.
        assert!(outside.join("keep.txt").is_file());

        assert_eq!(sweep_work_dir(&work_root).unwrap(), 0);
    }

    #[test]
    fn sweep_missing_dir_is_zero() {
        let dir = tempdir().unwrap();
        let missing = dir.path().join("does-not-exist");
        assert_eq!(sweep_work_dir(&missing).unwrap(), 0);
    }

    #[test]
    fn sweep_errors_when_work_root_is_a_file() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("work");
        fs::write(&path, "file").unwrap();
        let err = sweep_work_dir(&path).unwrap_err();
        let message = format!("{err:#}");
        assert!(
            message.contains("failed to read work directory"),
            "{message}"
        );
    }

    #[test]
    fn unix_now_returns_current_epoch_seconds() {
        let before = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let now = unix_now();
        let after = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();
        assert!(now >= before && now <= after);
        assert!(now > 1_700_000_000);
    }
}
