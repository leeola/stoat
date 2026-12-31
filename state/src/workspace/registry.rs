use super::{WorkspaceUid, persist::WorkspaceStateV1};
use crate::host::FsHost;
use serde::{Deserialize, Serialize};
use std::{
    io,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

/// Lightweight per-workspace metadata written beside each `<uid>.ron` state file
/// as a `<uid>.meta` sidecar.
///
/// Sidecars let a workspace finder and cross-workspace search list every
/// persisted workspace without parsing the heavy state RON, which carries full
/// buffer op logs. The `.meta` extension keeps them invisible to the
/// `extension == "ron"` state scans, so a resume never mistakes one for a state
/// file.
///
/// One wart is that a listing knows only its own instance. Workspace status
/// (active, background, inactive) is derived in-process at listing time, so the
/// open workspaces of another instance show as inactive. A restore does look for
/// other instances with [`crate::app::Stoat::session_is_open_elsewhere`], and it
/// brings a session that is open in one of them back as a copy.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceMeta {
    pub uid: WorkspaceUid,
    pub name: String,
    pub git_root: PathBuf,
    pub buffer_count: usize,
    /// Host this workspace's window was last handed to, or `None` when it is
    /// local. Carried here so the picker flags a row that leaves this machine
    /// without opening the workspace's whole state file.
    #[serde(default)]
    pub remote_host: Option<String>,
    /// The family root the session was created from, `None` for a session a
    /// launch opened. Defaults on a sidecar written before the field, so the
    /// listing reads it without a backfill from the state file.
    #[serde(default)]
    pub parent: Option<WorkspaceUid>,
}

/// A persisted workspace discovered by [`list_all`], pairing its metadata with
/// the state file it describes and that file's modification time.
///
/// The listing is consumed by the workspace picker and cross-workspace search.
#[derive(Clone, Debug)]
pub struct RegistryEntry {
    pub meta: WorkspaceMeta,
    pub state_path: PathBuf,
    pub mtime: SystemTime,
}

/// The sidecar path for a `<uid>.ron` state file, its path with a `.meta`
/// extension.
pub fn meta_path_for(state_path: &Path) -> PathBuf {
    state_path.with_extension("meta")
}

/// Write `meta` as the sidecar for `state_path`, atomically.
///
/// Each write takes a temporary file of its own, so two writes of one sidecar
/// never rename the other's bytes into place.
pub(crate) fn write_meta(
    meta: &WorkspaceMeta,
    state_path: &Path,
    fs: &dyn FsHost,
) -> io::Result<()> {
    let body = ron::ser::to_string_pretty(meta, ron::ser::PrettyConfig::default())
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
    fs.write_atomic(&meta_path_for(state_path), body.as_bytes())
}

/// List every persisted workspace across all git roots, newest state file first.
///
/// Reads each `<uid>.meta` sidecar under the workspace state directory. A legacy
/// `<uid>.ron` with no sidecar is backfilled by parsing its state (metadata
/// only, no op-log replay) and writing the sidecar.
pub fn list_all(fs: &dyn FsHost) -> io::Result<Vec<RegistryEntry>> {
    list_all_in(&stoat_log::workspace_state_dir()?, fs)
}

/// [`list_all`] against an explicit workspace-state directory so tests can run
/// it over a tempdir.
fn list_all_in(workspaces_dir: &Path, fs: &dyn FsHost) -> io::Result<Vec<RegistryEntry>> {
    if !fs.exists(workspaces_dir) {
        return Ok(Vec::new());
    }

    let mut entries = Vec::new();
    for root_entry in fs.list_dir(workspaces_dir)? {
        if !root_entry.is_dir {
            continue;
        }
        let root_dir = workspaces_dir.join(root_entry.name.as_str());
        for entry in fs.list_dir(&root_dir)? {
            let state_path = root_dir.join(entry.name.as_str());
            if state_path.extension().and_then(|s| s.to_str()) != Some("ron") {
                continue;
            }
            let Some(meta) = read_or_backfill(&state_path, fs) else {
                continue;
            };
            let mtime = fs
                .metadata(&state_path)
                .ok()
                .flatten()
                .map(|m| m.modified)
                .unwrap_or(UNIX_EPOCH);
            entries.push(RegistryEntry {
                meta,
                state_path,
                mtime,
            });
        }
    }

    entries.sort_by_key(|e| std::cmp::Reverse(e.mtime));
    Ok(entries)
}

/// Read the sidecar for `state_path`, or backfill it from the state file when
/// the sidecar is absent or unreadable. `None` when neither parses.
fn read_or_backfill(state_path: &Path, fs: &dyn FsHost) -> Option<WorkspaceMeta> {
    let meta_path = meta_path_for(state_path);
    if fs.exists(&meta_path)
        && let Some(meta) = read_meta(&meta_path, fs)
    {
        return Some(meta);
    }
    let meta = meta_from_state(state_path, fs)?;
    let _ = write_meta(&meta, state_path, fs);
    Some(meta)
}

pub(crate) fn read_meta(path: &Path, fs: &dyn FsHost) -> Option<WorkspaceMeta> {
    let mut buf = Vec::new();
    fs.read(path, &mut buf).ok()?;
    let body = String::from_utf8(buf).ok()?;
    ron::from_str(&body).ok()
}

fn meta_from_state(state_path: &Path, fs: &dyn FsHost) -> Option<WorkspaceMeta> {
    let mut buf = Vec::new();
    fs.read(state_path, &mut buf).ok()?;
    let body = String::from_utf8(buf).ok()?;
    let state: WorkspaceStateV1 = ron::from_str(&body).ok()?;
    Some(meta_of(&state))
}

/// The registry entry that a saved workspace state describes.
pub(crate) fn meta_of(state: &WorkspaceStateV1) -> WorkspaceMeta {
    WorkspaceMeta {
        uid: state.uid,
        name: state.name.clone(),
        git_root: state.git_root.clone(),
        buffer_count: state.buffers.entries.len(),
        remote_host: state.remote.as_ref().map(|target| target.host.clone()),
        parent: state.parent,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{host::FakeFs, workspace::Workspace};
    use std::sync::Arc;
    use stoat_scheduler::TestScheduler;

    #[test]
    fn save_writes_a_meta_sidecar_invisible_to_ron_scans() {
        let fake = FakeFs::new();
        let exec = Arc::new(TestScheduler::new()).executor();
        let git_root = PathBuf::from("/proj");
        let mut ws = Workspace::new(git_root.clone(), &exec, crate::test_notify());

        let state_path = PathBuf::from("/state/hash/7.ron");
        ws.save_state(&state_path, &fake).unwrap();

        let meta_path = meta_path_for(&state_path);
        assert_eq!(
            meta_path.extension().and_then(|s| s.to_str()),
            Some("meta"),
            "the sidecar hides from `extension == ron` scans"
        );
        let meta = read_meta(&meta_path, &fake).expect("the sidecar parses");
        assert_eq!(meta.git_root, git_root);
        assert_eq!(meta.name, ws.name);
        assert_eq!(meta.buffer_count, ws.buffers.len());
    }

    #[test]
    fn list_all_merges_roots_and_backfills_a_legacy_state_file() {
        let fake = FakeFs::new();
        let exec = Arc::new(TestScheduler::new()).executor();
        let dir = PathBuf::from("/state");

        let a = dir.join("hashA").join("1.ron");
        Workspace::new(PathBuf::from("/proj-a"), &exec, crate::test_notify())
            .save_state(&a, &fake)
            .unwrap();

        let b = dir.join("hashB").join("2.ron");
        Workspace::new(PathBuf::from("/proj-b"), &exec, crate::test_notify())
            .save_state(&b, &fake)
            .unwrap();
        fake.remove_file(&meta_path_for(&b)).unwrap();
        assert!(
            !fake.exists(&meta_path_for(&b)),
            "the legacy file starts without a sidecar"
        );

        let entries = list_all_in(&dir, &fake).unwrap();

        let mut roots: Vec<_> = entries.iter().map(|e| e.meta.git_root.clone()).collect();
        roots.sort();
        assert_eq!(
            roots,
            vec![PathBuf::from("/proj-a"), PathBuf::from("/proj-b")],
            "both roots merge into one listing"
        );
        assert!(
            fake.exists(&meta_path_for(&b)),
            "the legacy file's sidecar is backfilled"
        );
    }

    /// A state file written before the selection set recorded its primary still
    /// parses, so the listing shows it and backfills its sidecar.
    #[test]
    fn list_all_backfills_a_state_file_without_a_recorded_primary() {
        let fake = FakeFs::new();
        let exec = Arc::new(TestScheduler::new()).executor();
        let path = PathBuf::from("/state/hash/3.ron");
        Workspace::new(PathBuf::from("/proj"), &exec, crate::test_notify())
            .save_state(&path, &fake)
            .unwrap();
        fake.remove_file(&meta_path_for(&path)).unwrap();

        let mut buf = Vec::new();
        fake.read(&path, &mut buf).unwrap();
        let body = String::from_utf8(buf).unwrap();
        assert!(
            body.contains("newest"),
            "the saved editor records its primary"
        );
        let kept: Vec<&str> = body
            .lines()
            .filter(|line| !line.contains("newest"))
            .collect();
        fake.write(&path, kept.join("\n").as_bytes()).unwrap();

        let roots: Vec<PathBuf> = list_all_in(Path::new("/state"), &fake)
            .unwrap()
            .into_iter()
            .map(|entry| entry.meta.git_root)
            .collect();
        assert_eq!(
            (roots, fake.exists(&meta_path_for(&path))),
            (vec![PathBuf::from("/proj")], true),
        );
    }

    /// A sidecar written before sessions recorded their family still parses, so
    /// the listing reads it as a top-level session. The state file keeps the
    /// parent, so a backfill from the state file reports the parent instead.
    #[test]
    fn list_all_reads_a_sidecar_without_a_parent_as_top_level() {
        let fake = FakeFs::new();
        let exec = Arc::new(TestScheduler::new()).executor();
        let path = PathBuf::from("/state/hash/3.ron");
        let mut ws = Workspace::new(PathBuf::from("/proj"), &exec, crate::test_notify());
        ws.parent = Some(WorkspaceUid(7));
        ws.save_state(&path, &fake).unwrap();

        let meta_path = meta_path_for(&path);
        let mut buf = Vec::new();
        fake.read(&meta_path, &mut buf).unwrap();
        let body = String::from_utf8(buf).unwrap();
        assert!(
            body.contains("parent: Some("),
            "the saved sidecar records the parent"
        );
        let kept: Vec<&str> = body
            .lines()
            .filter(|line| !line.contains("parent"))
            .collect();
        fake.write(&meta_path, kept.join("\n").as_bytes()).unwrap();

        let parents: Vec<Option<WorkspaceUid>> = list_all_in(Path::new("/state"), &fake)
            .unwrap()
            .into_iter()
            .map(|entry| entry.meta.parent)
            .collect();
        assert_eq!(
            parents,
            [None],
            "the stripped sidecar parses without a backfill"
        );
    }
}
