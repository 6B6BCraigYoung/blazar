use super::*;
use std::fs;
use std::os::unix::fs::symlink;

#[test]
fn parent_grant_filters_protected_paths_files_hardlinks_and_aliases() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let state = home.join("private-state");
    let project = home.join("code");
    fs::create_dir_all(state.join("sessions")).unwrap();
    fs::create_dir_all(project.join(".claude")).unwrap();
    fs::write(state.join("arbitrary"), "fixture sensitive").unwrap();
    fs::write(project.join(".claude/CLAUDE.md"), "project guide").unwrap();
    fs::write(project.join(".blazar-oauth-token"), "fixture sensitive").unwrap();
    fs::write(project.join(".blazar-secret-pending"), "fixture sensitive").unwrap();
    fs::hard_link(state.join("arbitrary"), project.join("ordinary-name")).unwrap();
    symlink(&state, tmp.path().join("alias")).unwrap();
    symlink(&project, state.join("aliases-an-ordinary-project")).unwrap();
    let protected = vec![state.clone(), home.join("not-created-yet")];
    for root in [
        &state,
        &state.join("sessions"),
        &tmp.path().join("alias"),
        &state.join("aliases-an-ordinary-project"),
    ] {
        assert!(WorkspaceDir::open_scoped(root, &protected).is_err());
    }
    let dir = WorkspaceDir::open_scoped(&home, &protected).unwrap();
    assert!(dir.checked_root().unwrap().metadata().unwrap().is_dir());
    assert!(dir.permits_git_file("code/.claude/CLAUDE.md"));
    assert!(dir.permits_git_path("code/no-longer-there/note"));
    assert!(!dir.permits_git_path("not-created-yet/missing"));
    assert!(!dir.permits_git_path("code/nonexistent/.blazar-oauth-token"));
    assert!(!dir.permits_git_path("private-state/missing"));
    for rel in [
        "private-state/arbitrary",
        "code/ordinary-name",
        "deleted",
        "code/.blazar-oauth-token",
        "code\\.claude/CLAUDE.md",
    ] {
        assert!(!dir.permits_git_file(rel), "{rel}");
    }
    assert_eq!(
        dir.read("code/.claude/CLAUDE.md").unwrap().content,
        "project guide"
    );
    assert!(
        dir.list(".")
            .unwrap()
            .entries
            .iter()
            .all(|e| e.name != "private-state")
    );
    for p in [
        "private-state/arbitrary",
        "code/.blazar-oauth-token",
        "code/.blazar-secret-pending",
        "code/ordinary-name",
    ] {
        assert!(dir.read_bytes(p, 256).is_err(), "{p}");
        assert!(dir.write_text(p, "unsafe", None).is_err(), "{p}");
        assert!(dir.scan_files(p, 20, &[]).is_err(), "{p}");
    }
    assert!(
        dir.write_text("not-created-yet/new", "unsafe", None)
            .is_err()
    );
    assert!(!home.join("not-created-yet").exists());
    let entries = dir.scan_files(".", 100, &[]).unwrap().files;
    assert_eq!(
        entries.iter().map(|f| f.path.as_str()).collect::<Vec<_>>(),
        ["code/.claude/CLAUDE.md"]
    );
    // Ordinary file editor remains independently authorized.
    assert_eq!(
        WorkspaceDir::open(&home)
            .unwrap()
            .read("code/ordinary-name")
            .unwrap()
            .content,
        "fixture sensitive"
    );
    assert_eq!(
        fs::read_to_string(state.join("arbitrary")).unwrap(),
        "fixture sensitive"
    );
}

#[test]
fn moved_private_inodes_and_renamed_grant_are_denied() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("workspace");
    let secret = root.join("custom-account");
    fs::create_dir_all(secret.join("inner")).unwrap();
    fs::write(secret.join("inner/test-data"), "fixture").unwrap();
    let alias = tmp.path().join("workspace-alias");
    symlink(&root, &alias).unwrap();
    let dir = WorkspaceDir::open_scoped(&alias, std::slice::from_ref(&secret)).unwrap();
    fs::rename(&secret, root.join("renamed")).unwrap();
    assert!(dir.list("renamed/inner").is_err());
    assert!(dir.read("renamed/inner/test-data").is_err());
    assert!(dir.list(".").unwrap().entries.is_empty());
    assert!(dir.scan_files(".", 100, &[]).unwrap().files.is_empty());
    // If the historical path is gone, an independently created grant still
    // recognizes official profile markers using metadata alone.
    fs::write(root.join("renamed/.credentials.json"), "fixture").unwrap();
    assert!(WorkspaceDir::open_scoped(&root.join("renamed/inner"), &[]).is_err());
    let selected = tmp.path().join("second");
    fs::create_dir(&selected).unwrap();
    fs::remove_file(&alias).unwrap();
    symlink(&selected, &alias).unwrap();
    assert!(dir.list(".").is_err());
    assert!(dir.write_text("new", "unsafe", None).is_err());
    assert!(!selected.join("new").exists() && !root.join("new").exists());
}

#[test]
fn descriptor_renamed_after_traversal_cannot_be_used_for_publication() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("repo");
    let protected = tmp.path().join("private");
    fs::create_dir_all(root.join("nested")).unwrap();
    fs::create_dir(&protected).unwrap();
    fs::write(root.join("nested/data"), "fixture").unwrap();
    let dir = WorkspaceDir::open_scoped(&root, std::slice::from_ref(&protected)).unwrap();
    let parent = dir.directory("nested", false).unwrap();
    let (file, _) = dir.open_regular("nested/data").unwrap();
    fs::rename(root.join("nested"), protected.join("nested")).unwrap();
    symlink(protected.join("nested"), root.join("nested")).unwrap();
    assert!(dir.check_fd(&parent, "nested", false).is_err());
    assert!(dir.check_fd(&file, "nested/data", true).is_err());
}

#[test]
fn a_new_profile_alias_requires_a_fresh_grant_before_a_former_project_directory_is_read() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("project");
    let folder = root.join("previously-ordinary");
    let profile = tmp.path().join("registered-profile");
    fs::create_dir_all(&folder).unwrap();
    fs::write(folder.join("notes"), "fixture").unwrap();
    let old = WorkspaceDir::open_scoped(&root, std::slice::from_ref(&profile)).unwrap();
    assert_eq!(
        old.read("previously-ordinary/notes").unwrap().content,
        "fixture"
    );
    symlink(&folder, &profile).unwrap();
    assert!(old.read("previously-ordinary/notes").is_err());
    let new = WorkspaceDir::open_scoped(&root, std::slice::from_ref(&profile)).unwrap();
    assert!(new.list(".").unwrap().entries.is_empty());
    assert!(
        new.write_text("previously-ordinary/notes", "forbidden", None)
            .is_err()
    );
}

#[test]
fn rotating_a_credential_keeps_its_old_hardlinked_name_unavailable() {
    let tmp = tempfile::tempdir().unwrap();
    let private = tmp.path().join("account");
    let project = tmp.path().join("workspace");
    fs::create_dir(&private).unwrap();
    fs::create_dir(&project).unwrap();
    fs::write(private.join(".blazar-oauth-token"), "fixture old").unwrap();
    fs::write(private.join("nonstandard"), "fixture other").unwrap();
    fs::hard_link(private.join(".blazar-oauth-token"), project.join("unseen")).unwrap();
    fs::hard_link(private.join("nonstandard"), project.join("seen")).unwrap();
    let dir = WorkspaceDir::open_scoped(&project, std::slice::from_ref(&private)).unwrap();
    assert!(dir.read("seen").is_err());
    fs::write(private.join("pending"), "fixture new").unwrap();
    fs::rename(private.join("pending"), private.join(".blazar-oauth-token")).unwrap();
    fs::remove_file(private.join("nonstandard")).unwrap();
    for file in ["unseen", "seen"] {
        assert_eq!(project.join(file).metadata().unwrap().nlink(), 1);
        assert!(dir.read(file).is_err());
        assert!(dir.write_text(file, "unsafe", None).is_err());
    }
    assert!(dir.list(".").unwrap().entries.is_empty());
}
