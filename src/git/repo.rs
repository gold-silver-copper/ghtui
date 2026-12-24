//! Repository selection, fetching and object prefetching.
//!
//! A PR's diff is computed in the user's own clone when the current
//! directory is one (any remote pointing at the base repo counts, which covers
//! fork clones). There ghtui only writes refs under `refs/ghtui/` and never
//! touches branches, HEAD, the index or the working tree. Otherwise it keeps a
//! bare partial clone (`--filter=blob:none`) per repository in the cache.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex, OnceLock};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child, Command};
use tokio::task::JoinHandle;

use crate::git::blobs::BlobReader;
use crate::git::credentials::Credentials;
use crate::git::files::{ChangedFile, parse_raw};
use crate::git::{GitError, Oid, Version, git, piped, stdout};

/// `GIT_NO_LAZY_FETCH` lets us ask which objects are missing without
/// fetching them.
const NO_LAZY_FETCH_VERSION: Version = Version(2, 44, 0);
/// `git check-attr --source` reads attributes from a commit (needed in bare
/// repositories).
const CHECK_ATTR_SOURCE_VERSION: Version = Version(2, 40, 0);

/// Progress lines from long-running git commands (clone, fetch).
pub type Progress<'a> = &'a (dyn Fn(String) + Send + Sync);

#[derive(Debug, Clone)]
pub struct Repo {
    pub path: PathBuf,
    pub remote: String,
    /// A promisor (partial clone) remote: blobs may be missing locally.
    pub partial: bool,
    version: Version,
    credentials: Credentials,
}

/// git's empty tree: what a root commit is diffed against.
pub const EMPTY_TREE: &str = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";

/// Refs fetched for a PR (or a commit and its parent).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrRefs {
    /// The fetched PR head, even when `head` is a commit picked for display.
    pub pr_head: Option<Oid>,
    pub head: Oid,
    pub base: Oid,
    /// `merge-base(base, head)`: the diff runs from here to `head`, like
    /// GitHub's three-dot comparison.
    pub merge_base: Oid,
}

/// A commit in a PR.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Commit {
    pub oid: Oid,
    pub subject: String,
}

/// One lock per repository path: concurrent fetches into one repository
/// conflict on ref and pack locks.
fn repo_lock(path: &Path) -> Arc<tokio::sync::Mutex<()>> {
    static LOCKS: OnceLock<Mutex<HashMap<PathBuf, Arc<tokio::sync::Mutex<()>>>>> = OnceLock::new();
    let mut locks = crate::lock(LOCKS.get_or_init(Mutex::default));
    locks.entry(path.to_owned()).or_default().clone()
}

impl Repo {
    /// The user's clone containing `dir`, if it has a remote for
    /// `owner/name`.
    pub async fn find_local(dir: &Path, owner: &str, name: &str) -> Result<Option<Repo>, GitError> {
        match crate::git::local::clone_of(dir, owner, name).await? {
            Some(clone) => Self::open_local(&clone.top, &clone.remote).await.map(Some),
            None => Ok(None),
        }
    }

    /// The user's clone at `top`, fetching from `remote`.
    pub async fn open_local(top: &Path, remote: &str) -> Result<Repo, GitError> {
        let version = crate::git::version().await?;
        Self::open(top.to_owned(), remote, version, Credentials::Ambient).await
    }

    /// Where the cache keeps its clone of `owner/name`.
    pub fn cache_path(cache_root: &Path, owner: &str, name: &str) -> PathBuf {
        cache_root
            .join("repos")
            .join(owner.to_ascii_lowercase())
            .join(format!("{}.git", name.to_ascii_lowercase()))
    }

    /// The cache's clone of `owner/name`, if it has been made (never
    /// cloning it).
    pub async fn open_cached(
        cache_root: &Path,
        owner: &str,
        name: &str,
        credentials: Credentials,
    ) -> Result<Option<Repo>, GitError> {
        let path = Self::cache_path(cache_root, owner, name);
        if !path.join("HEAD").exists() {
            return Ok(None);
        }
        let version = crate::git::version().await?;
        Self::open(path, "origin", version, credentials)
            .await
            .map(Some)
    }

    /// Opens (cloning on first use) the cache clone of `url` at
    /// [`Self::cache_path`].
    pub async fn open_cache(
        cache_root: &Path,
        owner: &str,
        name: &str,
        url: &str,
        credentials: Credentials,
        progress: Progress<'_>,
    ) -> Result<Repo, GitError> {
        let path = Self::cache_path(cache_root, owner, name);
        let _guard = repo_lock(&path).lock_owned().await;
        let version = crate::git::version().await?;
        if !path.join("HEAD").exists() {
            // Clone next to the target and rename, so an interrupted clone
            // never leaves a half-made repository behind.
            let parent = path.parent().ok_or_else(|| {
                std::io::Error::other(format!("no parent for {}", path.display()))
            })?;
            std::fs::create_dir_all(parent)?;
            let tmp = parent.join(format!(".{name}.git.tmp-{}", std::process::id()));
            if tmp.exists() {
                std::fs::remove_dir_all(&tmp)?;
            }
            progress(format!("Cloning {owner}/{name}"));
            let mut cmd = git(None);
            credentials.apply(&mut cmd);
            cmd.args(["clone", "--bare", "--filter=blob:none", "--progress", url])
                .arg(&tmp);
            // A clone that fails, or is given up on (this future dropped,
            // which kills git), leaves nothing behind.
            let unfinished = Unfinished(tmp.clone());
            run_with_progress(cmd, "clone", None, progress).await?;
            std::fs::rename(&tmp, &path)?;
            drop(unfinished);
        }
        Self::open(path, "origin", version, credentials).await
    }

    async fn open(
        path: PathBuf,
        remote: &str,
        version: Version,
        credentials: Credentials,
    ) -> Result<Repo, GitError> {
        let mut repo = Repo {
            path,
            remote: remote.to_owned(),
            partial: false,
            version,
            credentials,
        };
        repo.partial = repo.is_promisor().await;
        Ok(repo)
    }

    pub(crate) fn cmd(&self) -> Command {
        let mut cmd = git(Some(&self.path));
        self.credentials.apply(&mut cmd);
        cmd
    }

    /// [`Self::cmd`], never fetching an object that isn't here.
    pub(crate) fn cmd_here(&self) -> Command {
        let mut cmd = self.cmd();
        cmd.env("GIT_NO_LAZY_FETCH", "1");
        cmd
    }

    pub(crate) async fn run(&self, args: &[&str]) -> Result<String, GitError> {
        stdout(&self.cmd().args(args).output().await?, &args.join(" "))
    }

    async fn is_promisor(&self) -> bool {
        let key = format!("remote.{}.promisor", self.remote);
        self.run(&["config", "--get", &key])
            .await
            .is_ok_and(|v| v.trim() == "true")
    }

    fn ref_name(number: u64, what: &str) -> String {
        format!("refs/ghtui/pr/{number}/{what}")
    }

    /// Fetches the PR head and its base branch into `refs/ghtui/pr/<N>/`
    /// and computes the merge base.
    ///
    /// `base_oid` is the base the PR had, when it's no longer its branch's
    /// tip: once merged with a merge commit, a PR's head is in its base
    /// branch, so the tip would leave nothing to diff.
    pub async fn fetch_pr(
        &self,
        number: u64,
        base_branch: &str,
        base_oid: Option<&Oid>,
        progress: Progress<'_>,
    ) -> Result<PrRefs, GitError> {
        let head_ref = Self::ref_name(number, "head");
        let base_ref = Self::ref_name(number, "base");
        progress(format!("Fetching #{number}"));
        let head_spec = format!("+refs/pull/{number}/head:{head_ref}");
        // A closed PR's base branch may no longer exist.
        if base_oid.is_some() {
            self.fetch(&[&head_spec], progress).await?;
        } else {
            let base_spec = format!("+refs/heads/{base_branch}:{base_ref}");
            self.fetch(&[&head_spec, &base_spec], progress).await?;
        }
        let head = self.rev_parse(&head_ref).await?;
        let base = match base_oid {
            Some(oid) => {
                self.ensure(oid, progress).await?;
                // Since-review and the commit picker read this same base.
                self.run(&["update-ref", &base_ref, oid]).await?;
                oid.clone()
            }
            None => self.rev_parse(&base_ref).await?,
        };
        let merge_base = self.merge_base(&base, &head).await?;
        Ok(PrRefs {
            pr_head: Some(head.clone()),
            head,
            base,
            merge_base,
        })
    }

    pub async fn merge_base(&self, a: &str, b: &str) -> Result<Oid, GitError> {
        Oid::parse(self.run(&["merge-base", a, b]).await?.trim())
    }

    /// Commits in `from..to`, oldest first.
    pub async fn commits(&self, from: &str, to: &str) -> Result<Vec<Commit>, GitError> {
        let out = self
            .run(&[
                "log",
                "--reverse",
                "--format=%H%x1f%s",
                &format!("{from}..{to}"),
            ])
            .await?;
        Ok(out
            .lines()
            .filter_map(|l| l.split_once('\u{1f}'))
            .filter_map(|(sha, subject)| {
                Some(Commit {
                    oid: Oid::parse(sha).ok()?,
                    subject: subject.to_owned(),
                })
            })
            .collect())
    }

    pub async fn rev_parse(&self, rev: &str) -> Result<Oid, GitError> {
        let out = self
            .run(&[
                "rev-parse",
                "--verify",
                "--quiet",
                &format!("{rev}^{{commit}}"),
            ])
            .await?;
        Oid::parse(out.trim())
    }

    /// Pins `sha` as `refs/ghtui/pr/<N>/seen/<sha>` so force-pushes and
    /// `git gc` can't remove a head we've shown.
    pub async fn pin_seen(&self, number: u64, sha: &str) -> Result<(), GitError> {
        let name = Self::ref_name(number, &format!("seen/{sha}"));
        self.run(&["update-ref", &name, sha]).await.map(drop)
    }

    /// Whether `rev` (e.g. `<sha>:<path>`) resolves locally, without lazy
    /// fetching.
    pub async fn has(&self, rev: &str) -> bool {
        self.cmd_here()
            .args(["cat-file", "-e", rev])
            .status()
            .await
            .is_ok_and(|s| s.success())
    }

    /// A commit against its first parent, the empty tree for a root commit;
    /// fetched by SHA if it isn't here.
    pub async fn commit_refs(&self, oid: &Oid, progress: Progress<'_>) -> Result<PrRefs, GitError> {
        self.ensure(oid, progress).await?;
        // Revision walking hides the parents of a shallow boundary commit.
        let commit = self.run(&["cat-file", "commit", oid]).await?;
        let parent = match commit
            .lines()
            .nth(1)
            .and_then(|l| l.strip_prefix("parent "))
        {
            Some(sha) => {
                let parent = Oid::parse(sha)?;
                if !self.has(&parent).await {
                    // Read one tree without deepening the clone's branches.
                    self.fetch(&["--depth=1", &parent], progress).await?;
                }
                parent
            }
            None => Oid::parse(EMPTY_TREE)?,
        };
        Ok(PrRefs {
            pr_head: None,
            head: oid.clone(),
            base: parent.clone(),
            merge_base: parent,
        })
    }

    /// The diff from one commit to another, each fetched by SHA if it
    /// isn't here.
    pub async fn range_refs(
        &self,
        from: &Oid,
        to: &Oid,
        progress: Progress<'_>,
    ) -> Result<PrRefs, GitError> {
        self.ensure(from, progress).await?;
        self.ensure(to, progress).await?;
        Ok(PrRefs {
            pr_head: None,
            head: to.clone(),
            base: from.clone(),
            merge_base: from.clone(),
        })
    }
    /// Fetches the remote's default branch into `into` (a ref name).
    pub async fn fetch_head(&self, into: &str, progress: Progress<'_>) -> Result<(), GitError> {
        self.fetch(&[&format!("+HEAD:{into}")], progress).await
    }

    /// Fetches `refspecs` (refs, or commits by SHA) from the remote,
    /// reporting git's progress.
    pub(crate) async fn fetch(
        &self,
        refspecs: &[&str],
        progress: Progress<'_>,
    ) -> Result<(), GitError> {
        let _guard = repo_lock(&self.path).lock_owned().await;
        let mut cmd = self.cmd();
        cmd.args([
            "fetch",
            "--no-tags",
            "--no-write-fetch-head",
            "--refmap=",
            "--progress",
            &self.remote,
        ])
        .args(refspecs);
        run_with_progress(cmd, "fetch", None, progress).await
    }

    /// Every file's path at `rev`.
    pub async fn file_names(&self, rev: &str) -> Result<Vec<String>, GitError> {
        let out = self
            .run(&["ls-tree", "-r", "-z", "--name-only", rev])
            .await?;
        Ok(out
            .split('\0')
            .filter(|p| !p.is_empty())
            .map(str::to_owned)
            .collect())
    }

    /// A file's text at `rev` (fetched, in a partial clone, if it isn't
    /// here).
    pub async fn file_text(&self, rev: &str, path: &str) -> Result<String, GitError> {
        self.run(&["cat-file", "blob", &format!("{rev}:{path}")])
            .await
    }
    /// Runs git here with this repository's credentials, `env` set and
    /// `input` on its stdin: for what the methods here don't cover (a
    /// wiki's commits, [`crate::wiki`]).
    pub(crate) async fn git(
        &self,
        args: &[&str],
        env: &[(&str, &str)],
        input: Option<String>,
    ) -> Result<String, GitError> {
        let mut cmd = self.cmd();
        cmd.args(args);
        for (key, value) in env {
            cmd.env(key, value);
        }
        let what = args.join(" ");
        match input {
            Some(input) => run_with_stdin(cmd, &what, input).await,
            None => stdout(&cmd.output().await?, &what),
        }
    }

    /// Makes sure a commit is here, fetching it by SHA if it isn't (e.g. a
    /// head that was force-pushed away). GitHub serves commits it still has
    /// even when no ref points at them.
    pub async fn ensure(&self, oid: &Oid, progress: Progress<'_>) -> Result<(), GitError> {
        if self.has(oid).await {
            return Ok(());
        }
        progress(format!("Fetching {}", crate::ui::text::short_sha(oid)));
        self.fetch(&[oid], progress).await
    }

    /// Files changed from `from` to `to`, with rename detection. In a
    /// partial clone git fetches the blobs rename detection needs in one
    /// batch.
    pub async fn changed_files(&self, from: &str, to: &str) -> Result<Vec<ChangedFile>, GitError> {
        let out = self
            .run(&["diff", "--raw", "-z", "--no-abbrev", "-M", from, to])
            .await?;
        parse_raw(&out)
    }

    /// Which of `oids` aren't present locally. Without `GIT_NO_LAZY_FETCH`
    /// (git < 2.44) this can't be asked safely, so everything counts as
    /// missing.
    pub async fn missing(&self, oids: &[String]) -> Result<Vec<String>, GitError> {
        if oids.is_empty() {
            return Ok(Vec::new());
        }
        if self.version < NO_LAZY_FETCH_VERSION {
            return Ok(oids.to_vec());
        }
        let mut cmd = self.cmd_here();
        cmd.args(["cat-file", "--batch-check=%(objectname)"]);
        let out = run_with_stdin(cmd, "cat-file --batch-check", oids.join("\n") + "\n").await?;
        Ok(out
            .lines()
            .filter_map(|l| l.strip_suffix(" missing"))
            .map(str::to_owned)
            .collect())
    }

    /// Fetches the given blobs in a single request if any are missing.
    /// Returns how many were fetched. No-op outside partial clones.
    pub async fn prefetch(&self, mut oids: Vec<String>) -> Result<usize, GitError> {
        if !self.partial {
            return Ok(0);
        }
        oids.sort_unstable();
        oids.dedup();
        let missing = self.missing(&oids).await?;
        if missing.is_empty() {
            return Ok(0);
        }
        let _guard = repo_lock(&self.path).lock_owned().await;
        // The same invocation git uses for its own lazy fetches, but for all
        // the blobs at once.
        let mut cmd = self.cmd();
        cmd.args([
            "-c",
            "fetch.negotiationAlgorithm=noop",
            "fetch",
            "--no-tags",
            "--no-write-fetch-head",
            "--recurse-submodules=no",
            "--filter=blob:none",
            "--progress",
            "--stdin",
            &self.remote,
        ]);
        let input = Some(missing.join("\n") + "\n");
        run_with_progress(cmd, "fetch --stdin", input, &|_| {}).await?;
        Ok(missing.len())
    }

    /// Paths marked `linguist-generated` or `linguist-vendored` in the
    /// `.gitattributes` at `commit`. Empty on git < 2.40.
    pub async fn generated_paths(
        &self,
        commit: &str,
        paths: &[&str],
    ) -> Result<HashSet<String>, GitError> {
        if paths.is_empty() || self.version < CHECK_ATTR_SOURCE_VERSION {
            return Ok(HashSet::new());
        }
        let mut cmd = self.cmd();
        cmd.args([
            "check-attr",
            "-z",
            "--stdin",
            &format!("--source={commit}"),
            "linguist-generated",
            "linguist-vendored",
        ]);
        let mut input = paths.join("\0");
        input.push('\0');
        let out = run_with_stdin(cmd, "check-attr", input).await?;
        let fields: Vec<&str> = out.split('\0').collect();
        let (triples, _) = fields.as_chunks::<3>();
        Ok(triples
            .iter()
            .filter(|[_, _, value]| matches!(*value, "set" | "true"))
            .map(|[path, _, _]| (*path).to_owned())
            .collect())
    }

    pub fn blob_reader(&self) -> Result<BlobReader, GitError> {
        let repo = self.clone();
        BlobReader::spawn(move || repo.cmd())
    }

    /// Paths in `commit` containing whole word `word`. Always empty on a
    /// partial clone so it never triggers lazy blob fetches.
    pub async fn grep_files(&self, commit: &str, word: &str) -> Result<Vec<String>, GitError> {
        if self.partial || word.is_empty() {
            return Ok(Vec::new());
        }
        let mut cmd = self.cmd_here();
        cmd.args(["grep", "-z", "-l", "-w", "-F", "-e", word, commit]);
        let output = cmd.output().await?;
        // git grep exits 1 when no files match.
        if output.status.code() == Some(1) {
            return Ok(Vec::new());
        }
        let out = stdout(&output, "grep")?;
        let prefix = format!("{commit}:");
        Ok(out
            .split('\0')
            .filter_map(|l| l.strip_prefix(&prefix))
            .map(str::to_owned)
            .collect())
    }
}

/// A clone being made: removed when dropped, unless it was moved into
/// place (then there's nothing there to remove).
struct Unfinished(PathBuf);

impl Drop for Unfinished {
    fn drop(&mut self) {
        if self.0.exists() {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
}

/// `cmd` with `input` on its stdin, and what it printed.
pub(crate) async fn run_with_stdin(
    mut cmd: Command,
    what: &str,
    input: String,
) -> Result<String, GitError> {
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn()?;
    let writer = feed(&mut child, input)?;
    let output = child.wait_with_output().await?;
    let _ = writer.await;
    stdout(&output, what)
}

/// Writes `input` to `child`'s piped stdin from its own task, so git can
/// fill its output pipes while it reads.
fn feed(child: &mut Child, input: String) -> Result<JoinHandle<()>, GitError> {
    let mut stdin = piped(child.stdin.take(), "stdin")?;
    Ok(tokio::spawn(async move {
        let _ = stdin.write_all(input.as_bytes()).await;
    }))
}

/// Runs `cmd` (writing `input` to its stdin, if any), reporting the
/// latest `--progress` line from stderr; what it prints isn't wanted. It
/// isn't timed: the transfer gives up when it goes quiet (see
/// [`crate::git::git`]), and git's silence says nothing, since it prints
/// nothing while a ref list or a packet of the pack is on its way.
async fn run_with_progress(
    mut cmd: Command,
    what: &str,
    input: Option<String>,
    progress: Progress<'_>,
) -> Result<(), GitError> {
    if input.is_some() {
        cmd.stdin(Stdio::piped());
    }
    cmd.stdout(Stdio::null()).stderr(Stdio::piped());
    let mut child = cmd.spawn()?;
    let writer = input.map(|input| feed(&mut child, input)).transpose()?;
    let mut stderr = piped(child.stderr.take(), "stderr")?;
    let mut all = Vec::new();
    let mut chunk = [0u8; 4096];
    let mut line = Vec::new();
    loop {
        let n = stderr.read(&mut chunk).await?;
        let Some(read) = chunk.get(..n).filter(|read| !read.is_empty()) else { break };
        all.extend_from_slice(read);
        for &b in read {
            if b == b'\r' || b == b'\n' {
                let text = String::from_utf8_lossy(&line).trim().to_owned();
                if !text.is_empty() {
                    progress(text);
                }
                line.clear();
            } else {
                line.push(b);
            }
        }
    }
    if let Some(writer) = writer {
        let _ = writer.await;
    }
    let status = child.wait().await?;
    if !status.success() {
        let stderr = String::from_utf8_lossy(&all);
        // Progress output is noise in an error; keep the real messages.
        let message: Vec<&str> = stderr
            .split(['\r', '\n'])
            .map(str::trim)
            .filter(|l| !l.is_empty() && !l.contains('%'))
            .collect();
        return Err(GitError::Failed {
            args: what.to_owned(),
            stderr: message.join("; "),
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A transfer is given up on when nothing arrives, however slowly it
    /// moves otherwise: never for its speed.
    #[test]
    fn git_gives_up_only_on_quiet_connections() {
        let cmd = git(None);
        let envs: HashMap<_, _> = cmd.as_std().get_envs().collect();
        let env = |key: &str| envs.get(std::ffi::OsStr::new(key)).copied().flatten();
        if std::env::var_os("GIT_HTTP_LOW_SPEED_LIMIT").is_none() {
            assert_eq!(env("GIT_HTTP_LOW_SPEED_LIMIT"), Some("1".as_ref()));
        }
    }

    /// In your clone, ghtui writes only under `refs/ghtui/`.
    #[tokio::test]
    async fn reading_a_pr_leaves_the_clones_own_refs_alone() {
        use crate::git::fixture::{commit, origin};
        use crate::git::set_up as git;
        let tmp = tempfile::tempdir().unwrap();
        let o = tmp.path().join("origin");
        origin(&o).await;
        commit(&o, &[("a.txt", "a\n")], "A").await;
        let url = format!("file://{}", o.display());
        git(tmp.path(), &["clone", "-q", &url, "local"]).await;
        let local = tmp.path().join("local");
        commit(&o, &[("b.txt", "b\n")], "B").await;
        git(&o, &["update-ref", "refs/pull/7/head", "main"]).await;

        let extra = "+refs/pull/*/head:refs/remotes/origin/pr/*";
        git(&local, &["config", "--add", "remote.origin.fetch", extra]).await;
        let refs = ["for-each-ref", "--format=%(refname) %(objectname)"];
        let before = git(&local, &refs).await;
        let repo = Repo::open_local(&local, "origin").await.unwrap();
        let pr = repo.fetch_pr(7, "main", None, &|_| {}).await.unwrap();
        assert_eq!(&*pr.head, git(&o, &["rev-parse", "main"]).await.trim());
        let after = git(&local, &refs).await;
        let own = |l: &&str| !l.starts_with("refs/ghtui/");
        assert_eq!(
            after.lines().filter(own).collect::<Vec<_>>(),
            before.lines().collect::<Vec<_>>()
        );
    }

    /// Its parent is fetched, or it says it can't be: it has one.
    #[tokio::test]
    async fn a_shallow_clones_commit_is_not_shown_as_a_root() {
        use crate::git::fixture::{commit, origin};
        use crate::git::set_up as git;
        let tmp = tempfile::tempdir().unwrap();
        let o = tmp.path().join("origin");
        origin(&o).await;
        let grandparent = commit(&o, &[("first.txt", "first\n")], "First").await;
        let parent = commit(&o, &[("a.txt", "a\n")], "A").await;
        let tip = commit(&o, &[("b.txt", "b\n")], "B").await;
        let url = format!("file://{}", o.display());
        git(tmp.path(), &["clone", "-q", "--depth=1", &url, "local"]).await;

        let local = tmp.path().join("local");
        let repo = Repo::open_local(&local, "origin").await.unwrap();
        let oid = Oid::parse(&tip).unwrap();
        let before = git(&local, &["show-ref", "--head"]).await;
        let refs = repo.commit_refs(&oid, &|_| {}).await.unwrap();
        let files = repo
            .changed_files(&refs.merge_base, &refs.head)
            .await
            .unwrap();
        let paths: Vec<&str> = files.iter().map(ChangedFile::path).collect();
        assert_eq!(paths, ["b.txt"]);
        assert_eq!(git(&local, &["show-ref", "--head"]).await, before);
        assert_eq!(git(&local, &["rev-list", "HEAD"]).await.trim(), tip);
        assert_eq!(git(&local, &["rev-list", &parent]).await.trim(), parent);
        assert!(!repo.has(&grandparent).await);
    }

    #[tokio::test]
    async fn grep_files_returns_unquoted_non_ascii_paths() {
        use crate::git::fixture::{commit, origin};
        use crate::git::set_up as git;

        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        origin(dir).await;
        git(dir, &["config", "core.quotePath", "true"]).await;
        let head = commit(dir, &[("café.rs", "fn helper() {}\n")], "add unicode").await;
        let repo = Repo::open_local(dir, "origin").await.unwrap();
        let files = repo.grep_files(&head, "helper").await.unwrap();
        assert_eq!(files, ["café.rs"]);
    }
}
