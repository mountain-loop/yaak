use crate::binary::new_binary_command;
use crate::error::Error::GenericError;
use crate::error::Result;
use crate::repository::open_repo;
use git2::{Repository, RepositoryState};
use std::fs;
use std::io::Write;
use std::path::Path;

fn merge_error() -> crate::error::Error {
    GenericError(
        "Yaak cannot safely reset this merge. Finish it in Git or run `git merge --abort`, then retry."
            .into(),
    )
}

fn merging(repo: &Repository) -> Result<bool> {
    Ok(repo.state() == RepositoryState::Merge || repo.path().join("MERGE_HEAD").try_exists()?)
}

pub(crate) fn ensure_no_merge(dir: &Path) -> Result<()> {
    if merging(&open_repo(dir)?)? {
        return Err(merge_error());
    }
    Ok(())
}

// Git removes MERGE_MSG when the merge ends, even on abort. A standalone flag
// could accidentally authorize a later user merge of the very same commits.
fn merge_marker(repo: &Repository, dir: &Path) -> Result<String> {
    let head = repo.head()?.peel_to_commit()?.id();
    let incoming = fs::read_to_string(repo.path().join("MERGE_HEAD"))?;
    let incoming = git2::Oid::from_str(incoming.trim())?;
    let dir = dir.canonicalize()?;
    let scope = dir.to_str().ok_or_else(merge_error)?;
    let stash = match fs::read_to_string(repo.path().join("MERGE_AUTOSTASH")) {
        Ok(oid) => git2::Oid::from_str(oid.trim())?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => git2::Oid::ZERO_SHA1,
        Err(e) => return Err(e.into()),
    };
    let key = format!("{head} {incoming} {stash} {scope}");
    let id = git2::Oid::hash_object(git2::ObjectType::Blob, key.as_bytes())?;
    Ok(format!("\n# Yaak merge: {id}\n"))
}

fn merge_in_scope(repo: &Repository, dir: &Path, initial: bool) -> Result<bool> {
    let root = repo.workdir().ok_or_else(merge_error)?.canonicalize()?;
    let dir = dir.canonicalize()?;
    let scope = dir.strip_prefix(root).map_err(|_| merge_error())?;
    if scope.as_os_str().is_empty() {
        return Ok(true);
    }
    let tree = repo.head()?.peel_to_tree()?;
    let diff = repo.diff_tree_to_index(Some(&tree), None, None)?;
    Ok(diff.deltas().all(|delta| {
        // At merge time even cleanly merged siblings prevent recovery. Afterwards
        // allow unrelated staged edits, but never abandon out-of-scope conflicts.
        let conflicted = delta.status() == git2::Delta::Conflicted;
        if !initial && !conflicted {
            return true;
        }
        // Restore cannot remove an unmerged path missing from HEAD. Even
        // stage 2 can refer to a new path after a rename on the other side.
        [delta.old_file(), delta.new_file()].iter().all(|file| {
            file.path().is_some_and(|path| {
                path.starts_with(scope) && (!conflicted || tree.get_path(path).is_ok())
            })
        })
    }))
}

// Git's diagnostics are localized. Check the exit status and the actual
// transition to an unresolved merge after ensure_no_merge instead.
pub(crate) fn record_merge_conflict(dir: &Path, status: std::process::ExitStatus) -> Result<bool> {
    if status.code() != Some(1) {
        return Ok(false);
    }
    let repo = open_repo(dir)?;
    if repo.state() != RepositoryState::Merge || !repo.index()?.has_conflicts() {
        return Ok(false);
    }
    if merge_in_scope(&repo, dir, true)? {
        let marker = merge_marker(&repo, dir)?;
        fs::OpenOptions::new()
            .append(true)
            .open(repo.path().join("MERGE_MSG"))?
            .write_all(marker.as_bytes())?;
    }
    Ok(true)
}

fn owns_merge(repo: &Repository, dir: &Path) -> Result<bool> {
    let message = fs::read(repo.path().join("MERGE_MSG"))?;
    Ok(repo.state() == RepositoryState::Merge
        && message.ends_with(merge_marker(repo, dir)?.as_bytes())
        && merge_in_scope(repo, dir, false)?)
}

pub(crate) fn recoverable_merge(repo: &Repository, dir: &Path) -> Result<bool> {
    if !merging(repo)? {
        return Ok(false);
    }
    if !owns_merge(repo, dir).unwrap_or(false) {
        return Err(merge_error());
    }
    Ok(true)
}

pub async fn git_reset_changes(dir: &Path) -> Result<()> {
    let mut cmd = new_binary_command(dir).await?;
    let (is_subdir, is_merging) = {
        let repo = open_repo(dir)?;
        let merging = recoverable_merge(&repo, dir)?;
        let root = repo.workdir().ok_or_else(merge_error)?.canonicalize()?;
        (dir.canonicalize()? != root, merging)
    };
    let args: &[&str] = if is_subdir {
        &["restore", "--staged", "--worktree", "--", "."]
    } else {
        &["reset", "--hard", "HEAD"]
    };

    let out = cmd
        .args(args)
        .output()
        .await
        .map_err(|e| GenericError(format!("failed to reset changes: {e}")))?;

    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(GenericError(format!("Failed to reset changes: {}", stderr.trim())));
    }

    if is_subdir && is_merging {
        // Quit without changing the index/worktree outside this directory. Git also
        // saves MERGE_AUTOSTASH to the stash list so those edits remain recoverable.
        let mut cmd = new_binary_command(dir).await?;
        let can_quit = {
            let repo = open_repo(dir)?;
            recoverable_merge(&repo, dir)? && !repo.index()?.has_conflicts()
        };
        if !can_quit {
            return Err(merge_error());
        }
        let out = cmd
            .args(["merge", "--quit"])
            .output()
            .await
            .map_err(|e| GenericError(format!("failed to quit merge: {e}")))?;
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr);
            return Err(GenericError(format!("Failed to quit merge: {}", stderr.trim())));
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn init_repo() -> (tempfile::TempDir, git2::Repository) {
        let tmp = tempfile::tempdir().unwrap();
        let repo = git2::Repository::init(tmp.path()).unwrap();
        let mut config = repo.config().unwrap();
        config.set_str("user.name", "Test").unwrap();
        config.set_str("user.email", "test@example.com").unwrap();
        config.set_bool("commit.gpgsign", false).unwrap();
        fs::create_dir(tmp.path().join("sync[1]")).unwrap();
        for path in [
            "sync[1]/request.yaml",
            "sync[1]/deleted.yaml",
            "outside.txt",
            "sibling.txt",
        ] {
            fs::write(tmp.path().join(path), "original").unwrap();
        }
        let mut index = repo.index().unwrap();
        index.add_all(["*"], git2::IndexAddOption::DEFAULT, None).unwrap();
        index.write().unwrap();
        let tree = repo.find_tree(index.write_tree().unwrap()).unwrap();
        let sig = git2::Signature::now("Test", "test@example.com").unwrap();
        repo.commit(Some("HEAD"), &sig, &sig, "Initial commit", &tree, &[]).unwrap();
        drop(tree);
        (tmp, repo)
    }

    fn commit_request(repo: &git2::Repository, content: &str) {
        commit_file(repo, "sync[1]/request.yaml", content);
    }

    fn commit_file(repo: &git2::Repository, path: &str, content: &str) {
        let path = Path::new(path);
        fs::write(repo.workdir().unwrap().join(path), content).unwrap();
        let mut index = repo.index().unwrap();
        index.add_path(path).unwrap();
        index.write().unwrap();
        let tree = repo.find_tree(index.write_tree().unwrap()).unwrap();
        let parent = repo.head().unwrap().peel_to_commit().unwrap();
        let sig = git2::Signature::now("Test", "test@example.com").unwrap();
        repo.commit(Some("HEAD"), &sig, &sig, "Update request", &tree, &[&parent]).unwrap();
    }

    fn diverge(repo: &Repository, conflict: &str, incoming_sibling: bool) {
        let base = repo.head().unwrap().peel_to_commit().unwrap();
        commit_file(repo, conflict, "theirs");
        if incoming_sibling {
            commit_file(repo, "outside.txt", "incoming edit");
        }
        let theirs = repo.head().unwrap().peel_to_commit().unwrap();
        repo.branch("incoming", &theirs, false).unwrap();
        repo.reset(base.as_object(), git2::ResetType::Hard, None).unwrap();
        commit_file(repo, conflict, "ours");
    }

    fn git(root: &Path, args: &[&str]) -> std::process::Output {
        std::process::Command::new("git").current_dir(root).args(args).output().unwrap()
    }

    async fn assert_refused(repo: &Repository, dir: &Path) {
        let root = repo.workdir().unwrap();
        let snapshot = || {
            let state = [
                "HEAD",
                "ORIG_HEAD",
                "MERGE_HEAD",
                "MERGE_MSG",
                "MERGE_MODE",
                "MERGE_AUTOSTASH",
                "AUTO_MERGE",
                "index",
                "FETCH_HEAD",
            ];
            let files = [
                "outside.txt",
                "sibling.txt",
                "sync[1]/request.yaml",
                "sync[1]/deleted.yaml",
                "sync[1]/renamed.yaml",
            ];
            (
                state.map(|name| fs::read(repo.path().join(name)).ok()),
                files.map(|name| fs::read(root.join(name)).ok()),
                repo.refname_to_id("refs/stash").ok(),
                repo.head().unwrap().target(),
            )
        };
        let before = snapshot();
        let error = crate::git_pull(dir).await.unwrap_err();
        assert!(error.to_string().contains("git merge --abort"), "{error}");
        assert_eq!(snapshot(), before);
        let error = git_reset_changes(dir).await.unwrap_err();
        assert!(error.to_string().contains("git merge --abort"), "{error}");
        assert_eq!(snapshot(), before);
    }

    #[tokio::test]
    async fn user_merge_is_untouched() {
        for conflict in ["sync[1]/request.yaml", "outside.txt"] {
            let (tmp, repo) = init_repo();
            let root = tmp.path();
            let sync = root.join("sync[1]");
            diverge(&repo, conflict, false);
            fs::write(root.join("sibling.txt"), "autostashed").unwrap();
            assert_eq!(git(root, &["merge", "--autostash", "incoming"]).status.code(), Some(1));
            assert!(repo.path().join("MERGE_AUTOSTASH").exists());
            if conflict != "outside.txt" {
                fs::write(root.join("outside.txt"), "staged").unwrap();
                assert!(git(root, &["add", "outside.txt"]).status.success());
                fs::write(root.join("outside.txt"), "unstaged").unwrap();
            }
            fs::write(sync.join("deleted.yaml"), "sync edit").unwrap();
            assert_refused(&repo, &sync).await;
            assert_refused(&repo, root).await;
            if conflict == "outside.txt" {
                assert!(git(root, &["merge", "--abort"]).status.success());
            } else {
                // Keep the unstaged sibling edit while committing the staged one.
                fs::write(root.join(conflict), "resolved").unwrap();
                assert!(git(root, &["add", "--", conflict]).status.success());
                assert_refused(&repo, &sync).await;
                let result = git(root, &["commit", "--no-edit"]);
                assert!(result.status.success(), "{}", String::from_utf8_lossy(&result.stderr));
                assert_eq!(fs::read_to_string(root.join("outside.txt")).unwrap(), "unstaged");
            }
            assert_eq!(repo.state(), git2::RepositoryState::Clean);
            assert_eq!(fs::read_to_string(root.join("sibling.txt")).unwrap(), "autostashed");
        }
    }

    #[tokio::test]
    async fn user_merge_waiting_for_commit_is_untouched() {
        let (tmp, repo) = init_repo();
        let root = tmp.path();
        diverge(&repo, "outside.txt", false);
        let result = git(root, &["merge", "--no-commit", "-Xtheirs", "incoming"]);
        assert!(result.status.success(), "{}", String::from_utf8_lossy(&result.stderr));
        assert_eq!(repo.state(), RepositoryState::Merge);
        assert_refused(&repo, &root.join("sync[1]")).await;
        assert!(git(root, &["merge", "--abort"]).status.success());
    }

    #[tokio::test]
    async fn yaak_merge_touching_siblings_needs_manual_recovery() {
        for conflict in ["sync[1]/request.yaml", "outside.txt"] {
            let (tmp, repo) = init_repo();
            let sync = tmp.path().join("sync[1]");
            diverge(&repo, conflict, conflict != "outside.txt");
            let error = crate::git_merge_branch(&sync, "incoming").await.unwrap_err();
            assert!(error.to_string().contains("Merge conflicts detected"), "{error}");
            assert_refused(&repo, &sync).await;
        }
    }

    #[tokio::test]
    async fn locally_deleted_conflict_needs_manual_recovery() {
        let (tmp, repo) = init_repo();
        let root = tmp.path();
        let sync = root.join("sync[1]");
        diverge(&repo, "sync[1]/request.yaml", false);
        assert!(git(root, &["rm", "--", "sync[1]/request.yaml"]).status.success());
        assert!(git(root, &["commit", "-m", "Delete locally"]).status.success());
        let error = crate::git_merge_branch(&sync, "incoming").await.unwrap_err();
        assert!(error.to_string().contains("Merge conflicts detected"), "{error}");
        assert_refused(&repo, &sync).await;
        assert!(git(root, &["merge", "--abort"]).status.success());
        assert!(!sync.join("request.yaml").exists());
    }

    #[tokio::test]
    async fn incoming_rename_with_content_conflict_needs_manual_recovery() {
        let (tmp, repo) = init_repo();
        let root = tmp.path();
        let sync = root.join("sync[1]");
        let path = "sync[1]/request.yaml";
        let content = "one\ntwo\nthree\nfour\nfive\nsix\nseven\neight\n";
        commit_file(&repo, path, content);
        // Keep enough lines identical for Git to detect the rename.
        assert!(git(root, &["switch", "-c", "incoming"]).status.success());
        assert!(git(root, &["mv", path, "sync[1]/renamed.yaml"]).status.success());
        fs::write(sync.join("renamed.yaml"), content.replace("four", "theirs")).unwrap();
        assert!(git(root, &["commit", "-am", "Rename and edit"]).status.success());
        assert!(git(root, &["switch", "-"]).status.success());
        commit_file(&repo, path, &content.replace("four", "ours"));
        let error = crate::git_merge_branch(&sync, "incoming").await.unwrap_err();
        assert!(error.to_string().contains("Merge conflicts detected"), "{error}");
        assert!(sync.join("renamed.yaml").exists());
        assert_refused(&repo, &sync).await;
        assert!(git(root, &["merge", "--abort"]).status.success());
    }

    #[tokio::test]
    async fn recovery_is_specific_to_one_merge_and_sync_directory() {
        let (tmp, repo) = init_repo();
        let root = tmp.path();
        let sync = root.join("sync[1]");
        diverge(&repo, "sync[1]/request.yaml", false);
        let error = crate::git_merge_branch(&sync, "incoming").await.unwrap_err();
        assert!(error.to_string().contains("Merge conflicts detected"), "{error}");
        assert_eq!(crate::git_pull(&sync).await.unwrap(), crate::PullResult::UncommittedChanges);
        assert_refused(&repo, root).await;
        assert!(git(root, &["merge", "--abort"]).status.success());
        assert_eq!(git(root, &["merge", "incoming"]).status.code(), Some(1));
        assert!(crate::git_merge_branch(&sync, "incoming").await.is_err());
        assert_refused(&repo, &sync).await;
    }

    #[tokio::test]
    async fn reset_subdir_recovers_from_conflicting_pull() {
        for autostash in [false, true] {
            let (remote_dir, remote_repo) = init_repo();
            let tmp = tempfile::tempdir().unwrap();
            let repo =
                git2::Repository::clone(remote_dir.path().to_str().unwrap(), tmp.path()).unwrap();
            let mut config = repo.config().unwrap();
            config.set_str("user.name", "Test").unwrap();
            config.set_str("user.email", "test@example.com").unwrap();
            config.set_bool("commit.gpgsign", false).unwrap();
            config.set_bool("merge.autostash", autostash).unwrap();
            let branch = repo.head().unwrap().shorthand().unwrap().to_string();
            let sync_dir = tmp.path().join("sync[1]");
            commit_request(&repo, "local request");
            commit_request(&remote_repo, "remote request");
            if autostash {
                fs::write(tmp.path().join("outside.txt"), "before merge edit").unwrap();
            }

            let error = crate::git_pull_merge(&sync_dir, "origin", &branch).await.unwrap_err();
            assert!(error.to_string().contains("Merge conflicts detected"), "{error}");
            let mut index = repo.index().unwrap();
            index.read(true).unwrap();
            assert!(index.has_conflicts());
            let autostash_path = repo.path().join("MERGE_AUTOSTASH");
            let autostash_oid = fs::read_to_string(&autostash_path)
                .ok()
                .map(|oid| git2::Oid::from_str(oid.trim()).unwrap());
            assert_eq!(autostash_oid.is_some(), autostash);

            fs::write(tmp.path().join("outside.txt"), "outside staged edit").unwrap();
            index.add_path(Path::new("outside.txt")).unwrap();
            index.write().unwrap();
            fs::write(tmp.path().join("outside.txt"), "outside worktree edit").unwrap();

            git_reset_changes(&sync_dir).await.unwrap();

            assert_eq!(repo.state(), git2::RepositoryState::Clean);
            index.read(true).unwrap();
            assert!(!index.has_conflicts());
            assert_eq!(fs::read_to_string(sync_dir.join("request.yaml")).unwrap(), "local request");
            assert_eq!(
                fs::read_to_string(tmp.path().join("outside.txt")).unwrap(),
                "outside worktree edit"
            );
            let outside = index.get_path(Path::new("outside.txt"), 0).unwrap();
            assert_eq!(repo.find_blob(outside.id).unwrap().content(), b"outside staged edit");
            if let Some(oid) = autostash_oid {
                assert!(!autostash_path.exists());
                assert_eq!(repo.refname_to_id("refs/stash").unwrap(), oid);
                let tree = repo.find_commit(oid).unwrap().tree().unwrap();
                let entry = tree.get_path(Path::new("outside.txt")).unwrap();
                assert_eq!(repo.find_blob(entry.id()).unwrap().content(), b"before merge edit");
            }
            assert!(matches!(
                crate::git_pull(&sync_dir).await.unwrap(),
                crate::PullResult::Diverged { .. }
            ));
        }
    }

    #[tokio::test]
    async fn reset_subdir_preserves_other_index_and_worktree_changes() {
        let (tmp, repo) = init_repo();
        let sync_dir = tmp.path().join("sync[1]");
        let mut index = repo.index().unwrap();
        for path in ["sync[1]/request.yaml", "sync[1]/added.yaml", "outside.txt"] {
            fs::write(tmp.path().join(path), "staged edit").unwrap();
            index.add_path(Path::new(path)).unwrap();
        }
        index.write().unwrap();
        fs::write(sync_dir.join("request.yaml"), "unstaged edit").unwrap();
        fs::write(tmp.path().join("outside.txt"), "outside worktree edit").unwrap();
        fs::remove_file(sync_dir.join("deleted.yaml")).unwrap();
        fs::write(sync_dir.join("untracked.txt"), "untracked").unwrap();

        git_reset_changes(&sync_dir).await.unwrap();

        assert_eq!(fs::read_to_string(sync_dir.join("request.yaml")).unwrap(), "original");
        assert_eq!(fs::read_to_string(sync_dir.join("deleted.yaml")).unwrap(), "original");
        assert!(!sync_dir.join("added.yaml").exists());
        assert_eq!(fs::read_to_string(sync_dir.join("untracked.txt")).unwrap(), "untracked");
        assert_eq!(
            fs::read_to_string(tmp.path().join("outside.txt")).unwrap(),
            "outside worktree edit"
        );
        assert_eq!(
            repo.status_file(Path::new("sync[1]/request.yaml")).unwrap(),
            git2::Status::CURRENT
        );
        let index = repo.index().unwrap();
        assert!(index.get_path(Path::new("sync[1]/added.yaml"), 0).is_none());
        let outside = index.get_path(Path::new("outside.txt"), 0).unwrap();
        assert_eq!(repo.find_blob(outside.id).unwrap().content(), b"staged edit");
    }

    #[tokio::test]
    async fn ordinary_root_reset_discards_tracked_changes() {
        let (tmp, _) = init_repo();
        let root = tmp.path();
        fs::write(root.join("outside.txt"), "staged").unwrap();
        assert!(git(root, &["add", "outside.txt"]).status.success());
        fs::remove_file(root.join("sync[1]/request.yaml")).unwrap();

        git_reset_changes(root).await.unwrap();

        assert_eq!(fs::read_to_string(root.join("outside.txt")).unwrap(), "original");
        assert_eq!(fs::read_to_string(root.join("sync[1]/request.yaml")).unwrap(), "original");
        assert!(git(root, &["diff", "--cached", "--quiet"]).status.success());
    }

    #[tokio::test]
    async fn reset_repo_root_still_resets_all_changes_and_clears_merge_state() {
        let (tmp, repo) = init_repo();
        diverge(&repo, "sync[1]/request.yaml", false);
        let error = crate::git_merge_branch(tmp.path(), "incoming").await.unwrap_err();
        assert!(error.to_string().contains("Merge conflicts detected"), "{error}");
        fs::write(tmp.path().join("outside.txt"), "staged edit").unwrap();
        let mut index = repo.index().unwrap();
        index.read(true).unwrap();
        index.add_path(Path::new("outside.txt")).unwrap();
        index.write().unwrap();
        fs::write(tmp.path().join("outside.txt"), "unstaged edit").unwrap();
        fs::write(tmp.path().join("sync[1]/request.yaml"), "inside edit").unwrap();
        assert_eq!(repo.state(), git2::RepositoryState::Merge);

        git_reset_changes(tmp.path()).await.unwrap();

        assert_eq!(fs::read_to_string(tmp.path().join("outside.txt")).unwrap(), "original");
        assert_eq!(fs::read_to_string(tmp.path().join("sync[1]/request.yaml")).unwrap(), "ours");
        assert_eq!(repo.status_file(Path::new("outside.txt")).unwrap(), git2::Status::CURRENT);
        assert_eq!(repo.state(), git2::RepositoryState::Clean);
    }
}
