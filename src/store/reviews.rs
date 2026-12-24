//! Review state (draft comments, reviewed marks) kept apart from the cache,
//! as one JSON file per pull request under the data directory, in the
//! account's folder (`<host>/<login>/`). A file is found whatever the case of
//! its repository's name, as GitHub does; a new one's is lowercase. Clearing
//! or discarding the cache never touches them. Files are replaced atomically, so a crash mid-write
//! leaves the previous version.

use std::collections::HashMap;
use std::ffi::OsStr;
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use crate::store::{Account, ReviewState, StoreError, lock};

/// Cheap to clone.
#[derive(Debug, Clone)]
pub struct Reviews {
    dir: PathBuf,
    account: Account,
    /// The file each PR's review was read from, by where a new one would
    /// be: it's saved there, never over one that wasn't read.
    read: Arc<Mutex<HashMap<PathBuf, PathBuf>>>,
}

/// What `dirs` have named `name`, in any case.
fn spelled(dirs: &[PathBuf], name: &OsStr) -> std::io::Result<Vec<PathBuf>> {
    let mut found = Vec::new();
    for dir in dirs {
        let entries = match std::fs::read_dir(dir) {
            Err(err) if err.kind() == ErrorKind::NotFound => continue,
            entries => entries?,
        };
        for entry in entries {
            let entry = entry?;
            if entry.file_name().eq_ignore_ascii_case(name) {
                found.push(entry.path());
            }
        }
    }
    Ok(found)
}

impl Reviews {
    /// Uses (and creates) `dir`.
    pub fn open(dir: &Path) -> Result<Self, StoreError> {
        std::fs::create_dir_all(dir)?;
        Ok(Self {
            dir: dir.to_owned(),
            account: Account::default(),
            read: Arc::default(),
        })
    }

    /// These reviews, keeping to `account`'s (as the cache does).
    #[must_use]
    pub fn for_account(self, account: Account) -> Self {
        Self { account, ..self }
    }

    /// The account's folder, and where in it a new review of the PR goes.
    fn path(&self, owner: &str, repo: &str, number: u64) -> Result<(PathBuf, PathBuf), StoreError> {
        for part in [owner, repo] {
            if part.is_empty() || part == "." || part == ".." || part.contains(['/', '\\', '\0']) {
                return Err(StoreError::Io(std::io::Error::other(format!(
                    "bad repository name {part:?}"
                ))));
            }
        }
        let scope = self.dir.join(self.account.scope());
        let names = [owner, repo].map(str::to_ascii_lowercase);
        let new = scope.join(names.join("/")).join(format!("{number}.json"));
        Ok((scope, new))
    }

    /// Where the PR's review is: in the file there is, whatever the case of
    /// its folders' names, else in `new`. Of several (older versions kept
    /// one for each spelling) it's the last written, those with drafts
    /// first; the rest are left alone, and found once it's gone.
    fn find(&self, scope: &Path, new: &Path) -> Result<PathBuf, StoreError> {
        let mut found = vec![scope.to_owned()];
        for name in new.strip_prefix(scope).into_iter().flatten() {
            found = spelled(&found, name)?;
        }
        if found.len() > 1 {
            tracing::warn!(?found, "a pull request's drafts are in several files");
        }
        let last = found.into_iter().max_by_key(|path| {
            let saved = std::fs::read(path).ok();
            let saved = saved.and_then(|b| serde_json::from_slice::<ReviewState>(&b).ok());
            let written = path.metadata().and_then(|m| m.modified()).ok();
            (saved.is_some_and(|s| !s.pending.is_empty()), written)
        });
        Ok(last.unwrap_or_else(|| new.to_owned()))
    }

    /// The PR's review state; empty if there's none.
    pub fn get(&self, owner: &str, repo: &str, number: u64) -> Result<ReviewState, StoreError> {
        let (scope, new) = self.path(owner, repo, number)?;
        let path = self.find(&scope, &new)?;
        let state = Self::read(&path)?;
        lock(&self.read).insert(new, path);
        Ok(state)
    }

    /// A file's review state. One that no longer parses is moved aside
    /// (never overwritten) and reads as empty.
    fn read(path: &Path) -> Result<ReviewState, StoreError> {
        let bytes = match std::fs::read(path) {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return Ok(ReviewState::default());
            }
            Err(err) => return Err(err.into()),
        };
        match serde_json::from_slice(&bytes) {
            Ok(state) => Ok(state),
            Err(err) => {
                let aside = path.with_extension(format!("corrupt-{}.json", crate::store::now()));
                tracing::warn!(%err, path = %path.display(), aside = %aside.display(), "review file unreadable; moved aside");
                std::fs::rename(path, &aside)?;
                Ok(ReviewState::default())
            }
        }
    }

    /// Replaces the PR's review state; an empty state removes its file.
    pub fn put(
        &self,
        owner: &str,
        repo: &str,
        number: u64,
        state: &ReviewState,
    ) -> Result<(), StoreError> {
        let (scope, new) = self.path(owner, repo, number)?;
        let read = lock(&self.read).get(&new).cloned();
        let path = read.map_or_else(|| self.find(&scope, &new), Ok)?;
        if *state == ReviewState::default() {
            return match std::fs::remove_file(&path) {
                Err(err) if err.kind() != std::io::ErrorKind::NotFound => Err(err.into()),
                _ => Ok(()),
            };
        }
        let dir = path.parent().unwrap_or(&self.dir);
        std::fs::create_dir_all(dir)?;
        let mut file = tempfile::NamedTempFile::new_in(dir)?;
        file.write_all(&serde_json::to_vec_pretty(state)?)?;
        file.as_file().sync_all()?;
        file.persist(&path).map_err(|e| StoreError::Io(e.error))?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::DraftComment;

    fn draft(body: &str) -> ReviewState {
        ReviewState {
            pending: vec![DraftComment {
                id: 1,
                path: "a.rs".into(),
                body: body.into(),
                line: Some(3),
                commit: "abc".into(),
                ..Default::default()
            }],
            ..ReviewState::default()
        }
    }

    #[test]
    fn round_trips_and_empty_removes() {
        let dir = tempfile::tempdir().unwrap();
        let reviews = Reviews::open(dir.path()).unwrap();
        let file = dir.path().join("o/r/1.json");
        assert_eq!(reviews.get("o", "r", 1).unwrap(), ReviewState::default());
        assert_eq!(ReviewState::default().next_draft_id(), 1);
        reviews.put("o", "r", 1, &draft("nit")).unwrap();
        assert_eq!(draft("nit").next_draft_id(), 2);
        assert!(file.exists());
        assert_eq!(reviews.get("o", "r", 1).unwrap(), draft("nit"));
        reviews.put("o", "r", 1, &draft("better")).unwrap();
        assert_eq!(reviews.get("o", "r", 1).unwrap(), draft("better"));
        reviews.put("o", "r", 1, &ReviewState::default()).unwrap();
        assert!(!file.exists());
    }

    #[test]
    fn corrupt_files_are_moved_aside_not_lost() {
        let dir = tempfile::tempdir().unwrap();
        let reviews = Reviews::open(dir.path()).unwrap();
        let path = dir.path().join("o/r/1.json");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, b"{not json").unwrap();
        assert_eq!(reviews.get("o", "r", 1).unwrap(), ReviewState::default());
        let kept: Vec<_> = std::fs::read_dir(path.parent().unwrap())
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        assert!(kept.iter().any(|n| n.contains("corrupt")), "{kept:?}");
    }

    #[test]
    fn keeps_accounts_apart() {
        let dir = tempfile::tempdir().unwrap();
        let account = Account::new("github.com", "aaaa", None);
        let reviews = Reviews::open(dir.path())
            .unwrap()
            .for_account(account.clone());
        reviews.put("o", "r", 1, &draft("mine")).unwrap();
        assert!(dir.path().join("github.com/token-aaaa/o/r/1.json").exists());
        account.sign_in("alice");
        assert_eq!(reviews.get("o", "r", 1).unwrap(), ReviewState::default());
        reviews.put("o", "r", 1, &draft("alice's")).unwrap();
        assert!(dir.path().join("github.com/alice/o/r/1.json").exists());
    }

    /// GitHub's names aren't case sensitive.
    #[test]
    fn a_links_case_does_not_hide_drafts() {
        let pr = |url: &str| match crate::route::Dest::from_url(url).target {
            crate::route::Target::Files(of) => of.pr().unwrap().clone(),
            other => panic!("{other:?}"),
        };
        let a = pr("https://github.com/OctoCat/Hello-World/pull/12/files");
        let b = pr("https://github.com/octocat/hello-world/pull/12/files");
        let dir = tempfile::tempdir().unwrap();
        let reviews = Reviews::open(dir.path()).unwrap();
        (reviews.put(&a.repo.owner, &a.repo.name, a.number, &draft("nit"))).unwrap();
        let found = reviews.get(&b.repo.owner, &b.repo.name, b.number);
        assert_eq!(found.unwrap(), draft("nit"));
    }

    #[test]
    fn rejects_path_tricks() {
        let dir = tempfile::tempdir().unwrap();
        let reviews = Reviews::open(dir.path()).unwrap();
        assert!(reviews.put("..", "r", 1, &draft("x")).is_err());
        assert!(reviews.put("o", "a/b", 1, &draft("x")).is_err());
    }

    /// Older versions kept a file for each spelling. Whatever is read and
    /// saved, each of their drafts is still on disk, and none is hidden for
    /// good.
    #[test]
    fn drafts_under_other_spellings_are_found_and_never_lost() {
        let dir = tempfile::tempdir().unwrap();
        let write = |repo: &str, body: &str, at: u64| {
            let folder = dir.path().join(repo);
            std::fs::create_dir_all(&folder).unwrap();
            let mut saved = draft(body);
            // Two alike are two.
            let second = crate::store::DraftComment {
                id: 2,
                ..saved.pending[0].clone()
            };
            saved.pending.push(second);
            let file = folder.join("1.json");
            std::fs::write(&file, serde_json::to_vec(&saved).unwrap()).unwrap();
            let time = std::time::UNIX_EPOCH + std::time::Duration::from_secs(at);
            let opened = std::fs::File::options().write(true).open(&file).unwrap();
            opened.set_modified(time).unwrap();
            (file, saved)
        };
        let kept = |(file, saved): &(PathBuf, ReviewState)| {
            assert_eq!(&Reviews::read(file).unwrap(), saved, "{}", file.display());
        };
        let reviews = Reviews::open(dir.path()).unwrap();
        let older = write("O/R", "older", 1_000);
        assert_eq!(reviews.get("o", "r", 1).unwrap(), older.1);
        // Where paths aren't case sensitive, there's one spelling only.
        if dir.path().join("o/r").exists() {
            return;
        }
        let newer = write("o/R", "newer", 2_000);
        assert_eq!(reviews.get("O", "r", 1).unwrap(), newer.1);
        (kept(&older), kept(&newer));

        // Saved where it was read, emptied and written again: the other
        // one, not read, is left alone.
        for state in [draft("more"), ReviewState::default(), draft("again")] {
            reviews.put("O", "R", 1, &state).unwrap();
            assert_eq!(Reviews::read(&newer.0).unwrap(), state);
            kept(&older);
        }
        // Without drafts it doesn't hide the other's, which are read next.
        let reviewed = ReviewState {
            last_reviewed_head: Some("abc".into()),
            ..ReviewState::default()
        };
        reviews.put("o", "r", 1, &reviewed).unwrap();
        assert_eq!(reviews.get("o", "r", 1).unwrap(), older.1);
        assert!(!dir.path().join("o/r").exists(), "no third file");
    }
}
