//! Review state (draft comments, reviewed marks) kept apart from the cache,
//! as one JSON file per pull request under the data directory, in the
//! account's folder (`<host>/<login>/`), the repository's in lowercase
//! (GitHub's names aren't case sensitive). Clearing or discarding the cache
//! never touches it. Files are replaced atomically, so a crash mid-write
//! leaves the previous version.

use std::io::Write;
use std::path::{Path, PathBuf};

use crate::store::{Account, ReviewState, StoreError};

/// Cheap to clone.
#[derive(Debug, Clone)]
pub struct Reviews {
    dir: PathBuf,
    account: Account,
}

impl Reviews {
    /// Uses (and creates) `dir`.
    pub fn open(dir: &Path) -> Result<Self, StoreError> {
        std::fs::create_dir_all(dir)?;
        Ok(Self {
            dir: dir.to_owned(),
            account: Account::default(),
        })
    }

    /// These reviews, keeping to `account`'s (as the cache does).
    #[must_use]
    pub fn for_account(self, account: Account) -> Self {
        Self { account, ..self }
    }

    fn path(&self, owner: &str, repo: &str, number: u64) -> Result<PathBuf, StoreError> {
        for part in [owner, repo] {
            if part.is_empty() || part == "." || part == ".." || part.contains(['/', '\\', '\0']) {
                return Err(StoreError::Io(std::io::Error::other(format!(
                    "bad repository name {part:?}"
                ))));
            }
        }
        Ok(self
            .dir
            .join(self.account.scope())
            .join(owner.to_ascii_lowercase())
            .join(repo.to_ascii_lowercase())
            .join(format!("{number}.json")))
    }

    /// The PR's review state; empty if there's none. What older versions
    /// kept under the name's other spellings is moved into it.
    pub fn get(&self, owner: &str, repo: &str, number: u64) -> Result<ReviewState, StoreError> {
        let path = self.path(owner, repo, number)?;
        let mut state = Self::read(&path)?;
        let spelled = |dir: &Path, name: &str| -> Vec<PathBuf> {
            let entries = std::fs::read_dir(dir).into_iter().flatten().flatten();
            let same = entries.filter(|e| e.file_name().eq_ignore_ascii_case(name));
            same.map(|e| e.path()).collect()
        };
        let owners = spelled(&self.dir.join(self.account.scope()), owner);
        for dir in owners.iter().flat_map(|dir| spelled(dir, repo)) {
            let old = dir.join(format!("{number}.json"));
            // Where paths aren't case sensitive either, it's the same file.
            if !old.exists() || old.canonicalize().ok() == path.canonicalize().ok() {
                continue;
            }
            state.absorb(Self::read(&old)?);
            self.put(owner, repo, number, &state)?;
            // One that no longer parsed was moved aside.
            if old.exists() {
                std::fs::remove_file(&old)?;
            }
        }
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
        let path = self.path(owner, repo, number)?;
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

    /// Older versions kept a folder for each spelling: all their drafts
    /// are found, once, and stay deleted.
    #[test]
    fn drafts_kept_under_other_spellings_are_joined() {
        let dir = tempfile::tempdir().unwrap();
        let reviews = Reviews::open(dir.path()).unwrap();
        (reviews.put("octocat", "hello", 12, &draft("lower"))).unwrap();
        // Where paths aren't case sensitive, there's one spelling only.
        if dir.path().join("OCTOCAT").exists() {
            return;
        }
        for (repo, body) in [("OctoCat/Hello", "upper"), ("octocat/HELLO", "mixed")] {
            let at = dir.path().join(repo);
            std::fs::create_dir_all(&at).unwrap();
            let mut state = draft(body);
            state.reviewed_hunks = vec![body.into()];
            std::fs::write(at.join("12.json"), serde_json::to_vec(&state).unwrap()).unwrap();
        }
        let found = reviews.get("OctoCat", "Hello", 12).unwrap();
        let mut bodies: Vec<&str> = found.pending.iter().map(|d| &*d.body).collect();
        bodies.sort_unstable();
        assert_eq!(bodies, ["lower", "mixed", "upper"]);
        let ids: Vec<u64> = found.pending.iter().map(|d| d.id).collect();
        assert_eq!(ids, [1, 2, 3], "each its own");
        assert_eq!(found.reviewed_hunks.len(), 2);
        assert_eq!(reviews.get("octocat", "hello", 12).unwrap(), found);
        let none = ReviewState::default();
        reviews.put("octocat", "hello", 12, &none).unwrap();
        assert_eq!(reviews.get("OctoCat", "Hello", 12).unwrap(), none);
    }

    #[test]
    fn rejects_path_tricks() {
        let dir = tempfile::tempdir().unwrap();
        let reviews = Reviews::open(dir.path()).unwrap();
        assert!(reviews.put("..", "r", 1, &draft("x")).is_err());
        assert!(reviews.put("o", "a/b", 1, &draft("x")).is_err());
    }

    #[test]
    fn moving_one_old_review_keeps_each_draft() {
        let dir = tempfile::tempdir().unwrap();
        let reviews = Reviews::open(dir.path()).unwrap();
        let old = dir.path().join("O/R");
        std::fs::create_dir_all(&old).unwrap();
        let mut saved = draft("nit");
        let mut second = saved.pending[0].clone();
        second.id = 2;
        saved.pending.push(second);
        std::fs::write(old.join("1.json"), serde_json::to_vec(&saved).unwrap()).unwrap();
        assert_eq!(reviews.get("O", "R", 1).unwrap().pending.len(), 2);
    }
}
