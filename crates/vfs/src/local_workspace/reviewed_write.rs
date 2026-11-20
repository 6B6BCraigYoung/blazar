use super::*;
use std::fs::Metadata;
use std::sync::Arc;

/// A validated text replacement in a private staging directory. Dropping it
/// before publication releases the shared Blazar save lock without editing the file.
pub struct ReviewedWrite {
    root: Arc<WorkspaceDir>,
    path: String,
    name: String,
    lock: SaveLock,
    original_version: Metadata,
    staged_version: Metadata,
}

impl WorkspaceDir {
    /// Stage and sync the new text before the caller locks its authorization store.
    pub fn prepare_reviewed_text(
        self: &Arc<Self>,
        path: &str,
        original_version: &Metadata,
        before: &str,
        after: &str,
    ) -> Result<ReviewedWrite> {
        if path != safe_relative_path(path)?
            || path.split('/').any(reserved_entry)
            || before == after
            || [before, after]
                .iter()
                .any(|s| s.len() as u64 > MAX_READ_BYTES || s.contains('\0'))
        {
            return Err(VfsError::Folder("文件不符合审核后的文本替换条件".into()));
        }
        let (parent, name) = self.parent(path, false)?;
        let lock = SaveLock::acquire(&parent, &name)?;
        if self.read_snapshot_bytes(path, original_version, MAX_READ_BYTES)? != before.as_bytes() {
            return Err(VfsError::Folder("文件内容已变化，请重新审核".into()));
        }
        let staged = lock.stage(after, original_version.mode() & 0o777, path)?;
        Ok(ReviewedWrite {
            root: self.clone(),
            path: path.into(),
            name,
            lock,
            original_version: original_version.clone(),
            staged_version: staged.metadata().map_err(TransportError::from)?,
        })
    }
}

impl ReviewedWrite {
    /// All copying and syncing has completed. Recheck both path identities and
    /// publish a single ordinary file via fixed directory descriptors.
    pub fn publish(self) -> Result<()> {
        self.root.checked_root()?;
        self.root.check_fd(
            &self.lock.parent,
            self.path.rsplit_once('/').map_or("", |(p, _)| p),
            false,
        )?;
        // Rewalk every ancestor even when the directory inode stays put: a
        // previously ordinary ancestor can gain a credential-store marker.
        let (_current, metadata) = self.root.open_regular(&self.path)?;
        let staged = File::from(
            openat(&self.lock.dir, "pending", READ_FILE, Mode::empty())
                .map_err(|e| fs_error(e, &self.path))?,
        );
        if !same_version(&metadata, &self.original_version) {
            return Err(VfsError::VersionConflict);
        }
        if !same_version(
            &staged.metadata().map_err(TransportError::from)?,
            &self.staged_version,
        ) {
            return Err(VfsError::Folder("暂存文件在审核后已变化".into()));
        }
        rustix::fs::renameat(
            &self.lock.dir,
            "pending",
            &self.lock.parent,
            self.name.as_str(),
        )
        .map_err(|e| fs_error(e, &self.path))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::symlink;

    #[test]
    fn staged_replacement_honors_the_editor_lock_and_checks_both_files_before_rename() {
        let temp = tempfile::tempdir().unwrap();
        fs::write(temp.path().join("file"), "original").unwrap();
        let root = Arc::new(WorkspaceDir::open_scoped(temp.path(), &[]).unwrap());
        let version = root.scoped_file_metadata("file").unwrap();
        let stage = || {
            root.prepare_reviewed_text("file", &version, "original", "reviewed")
                .unwrap()
        };
        let pending = stage();
        assert_eq!(
            fs::read_to_string(temp.path().join("file")).unwrap(),
            "original"
        );
        assert!(root.write_text("file", "other", None).is_err());
        drop(pending);
        assert_eq!(fs::read_dir(temp.path()).unwrap().count(), 1);
        let pending = stage();
        let hidden = fs::read_dir(temp.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .find(|e| e.path().is_dir())
            .unwrap()
            .path();
        fs::write(hidden.join("pending"), "tamper").unwrap();
        assert!(pending.publish().is_err());
        assert_eq!(
            fs::read_to_string(temp.path().join("file")).unwrap(),
            "original"
        );
        let pending = stage();
        fs::rename(temp.path().join("file"), temp.path().join("renamed")).unwrap();
        symlink("renamed", temp.path().join("file")).unwrap();
        assert!(pending.publish().is_err());
        assert_eq!(
            fs::read_to_string(temp.path().join("renamed")).unwrap(),
            "original"
        );
    }

    #[test]
    fn moving_a_directory_after_staging_does_not_publish_into_its_new_location() {
        let temp = tempfile::tempdir().unwrap();
        let project = temp.path().join("project");
        fs::create_dir_all(project.join("source")).unwrap();
        fs::write(project.join("source/file"), "old").unwrap();
        let root = Arc::new(WorkspaceDir::open_scoped(&project, &[]).unwrap());
        let version = root.scoped_file_metadata("source/file").unwrap();
        let staged = root
            .prepare_reviewed_text("source/file", &version, "old", "new")
            .unwrap();
        fs::rename(project.join("source"), temp.path().join("elsewhere")).unwrap();
        fs::create_dir(project.join("source")).unwrap();
        fs::write(project.join("source/file"), "old").unwrap();
        assert!(staged.publish().is_err());
        for file in [
            project.join("source/file"),
            temp.path().join("elsewhere/file"),
        ] {
            assert_eq!(fs::read_to_string(file).unwrap(), "old");
        }
    }
    #[test]
    fn a_new_private_marker_in_an_ancestor_revokes_a_staged_write() {
        let temp = tempfile::tempdir().unwrap();
        let project = temp.path().join("project");
        let file = project.join("src/tools/file");
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, "original").unwrap();
        let root = Arc::new(WorkspaceDir::open_scoped(&project, &[]).unwrap());
        let version = root.scoped_file_metadata("src/tools/file").unwrap();
        let staged = root
            .prepare_reviewed_text("src/tools/file", &version, "original", "new")
            .unwrap();
        fs::write(project.join("src/.credentials.json"), "synthetic marker").unwrap();
        assert!(staged.publish().is_err());
        assert_eq!(fs::read_to_string(file).unwrap(), "original");
    }
}
