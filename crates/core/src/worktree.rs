//! Git worktree isolation: linked worktrees for isolated agents.
//!
//! A linked worktree is a second checkout of the same repository (its own
//! index, `HEAD`, and working tree, sharing the object store and refs). This
//! module creates and removes them under `<common-dir>/shuvarie/worktrees/`
//! and keeps the dirty-state handoff exact:
//!
//! - `ensure` backs `--worktree <name>`: create or reuse a worktree named by
//!   the user. A newly created one starts clean at `HEAD` on branch
//!   `shuvarie/<name>`.
//! - `fork` backs a subagent's `worktree: "fork"`: a snapshot commit of the
//!   caller's *current* working tree (tracked changes, deletions, and
//!   untracked non-ignored files) becomes the fork branch's base, so the child
//!   starts clean and its own edits are exactly `snapshot..final`.
//! - `commit_all` / `diff_binary` / `apply_patch` / `diffstat` carry a fork's
//!   changes back onto the caller's working tree.
//!
//! Discovery goes through `gix` (the same library the TUI's sidebar and
//! unstaged guard use); mutation shells out to `git` because gix deliberately
//! does not write worktree-to-index additions (see `src/tui/git_status.rs`),
//! and `git worktree` / `git apply` already handle filters, modes, symlinks,
//! and hooks.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

/// Directory (inside the shared git dir) holding the worktrees Shuvarie
/// creates. Hidden from every repo walk and from `git status`.
const MANAGED_DIR: &str = "shuvarie";
const WORKTREES_SUBDIR: &str = "worktrees";

/// Identities used for Shuvarie's own snapshot/commit objects when the
/// repository has no `user.name` / `user.email` configured, so isolation
/// never fails on an unconfigured machine.
const FALLBACK_NAME: &str = "Shuvarie";
const FALLBACK_EMAIL: &str = "shuvarie@localhost";

/// Where a path sits inside its repository.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoInfo {
    /// The checkout root of the (main or linked) worktree the path is in.
    pub workdir: PathBuf,
    /// The shared git directory (`.git`, or the main repo's `.git` when this
    /// is itself a linked worktree).
    pub common_dir: PathBuf,
    /// The subdirectory of `workdir` the path lies in (empty at the root).
    pub prefix: PathBuf,
}

/// One linked (or main) worktree checkout, mapped through the starting
/// project's subdirectory prefix.
#[derive(Debug, Clone)]
pub struct WorktreeCheckout {
    /// Logical name: the managed directory's last component (or the name the
    /// caller asked for when the worktree was matched by branch/checkout).
    pub name: String,
    /// The checked-out branch, when attached.
    pub branch: Option<String>,
    /// The checkout root (the worktree's top-level directory).
    pub workdir: PathBuf,
    /// The directory the agent runs in: `workdir` plus the project's
    /// subdirectory prefix, so a project rooted in a subdirectory of the
    /// repository keeps the same relative layout in its worktree.
    pub agent_root: PathBuf,
    /// The snapshot commit a fork branch starts from (`fork` only). The
    /// patch to integrate is `snapshot..final`, never a merge of the branch.
    pub snapshot: Option<String>,
    /// The shared git directory, kept for removal/branch operations.
    pub common_dir: PathBuf,
    /// Non-fatal problem worth surfacing (e.g. submodule initialization).
    pub warning: Option<String>,
}

fn canonical(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// Discovers the repository a path sits in. `None` for a non-repository,
/// a bare repository, or a path whose workdir cannot be resolved.
pub fn discover(path: &Path) -> Option<RepoInfo> {
    let path = canonical(path);
    let repo = gix::discover(&path).ok()?;
    if repo.is_bare() {
        return None;
    }
    let workdir = canonical(repo.workdir()?);
    let common_dir = canonical(repo.common_dir());
    let prefix = path.strip_prefix(&workdir).ok()?.to_path_buf();
    Some(RepoInfo {
        workdir,
        common_dir,
        prefix,
    })
}

/// The sanitized directory component a worktree name maps to under the
/// managed worktrees directory. Slashes (legal in branch names) and anything
/// else unsafe in a path become `-`.
pub fn dir_component(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    for ch in name.chars() {
        if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.') {
            out.push(ch);
        } else {
            out.push('-');
        }
    }
    let out = out.trim_matches('-').to_string();
    if out.is_empty() || out == "." || out == ".." {
        "worktree".to_string()
    } else {
        out
    }
}

/// Validates a user-supplied worktree name before it becomes a directory and
/// a branch component.
pub fn validate_name(name: &str) -> Result<(), String> {
    let name = name.trim();
    if name.is_empty() {
        return Err("worktree name must not be empty".into());
    }
    if name.starts_with('-') {
        return Err(format!(
            "invalid worktree name `{name}`: must not start with '-'"
        ));
    }
    if name == "." || name == ".." || name.contains("..") {
        return Err(format!(
            "invalid worktree name `{name}`: must not contain '..'"
        ));
    }
    if name.starts_with('/') || name.ends_with('/') || name.contains("//") {
        return Err(format!("invalid worktree name `{name}`"));
    }
    Ok(())
}

/// A worktree list entry, parsed from `git worktree list --porcelain`.
#[derive(Clone)]
struct WorktreeEntry {
    workdir: PathBuf,
    branch: Option<String>,
}

fn list_worktrees(common_dir: &Path) -> Result<Vec<WorktreeEntry>, String> {
    let text = git_text(common_dir, &["worktree", "list", "--porcelain"], None)?;
    let mut entries: Vec<WorktreeEntry> = Vec::new();
    let mut current: Option<WorktreeEntry> = None;
    for line in text.lines() {
        if let Some(path) = line.strip_prefix("worktree ") {
            if let Some(entry) = current.take() {
                entries.push(entry);
            }
            current = Some(WorktreeEntry {
                workdir: canonical(Path::new(path)),
                branch: None,
            });
        } else if let Some(rest) = line.strip_prefix("branch ")
            && let Some(entry) = current.as_mut()
        {
            entry.branch = Some(rest.strip_prefix("refs/heads/").unwrap_or(rest).to_string());
        }
    }
    if let Some(entry) = current {
        entries.push(entry);
    }
    Ok(entries)
}

fn branch_exists(common_dir: &Path, branch: &str) -> Result<bool, String> {
    let full = format!("refs/heads/{branch}");
    let out = git_output(
        common_dir,
        &["rev-parse", "--verify", "--quiet", &full],
        None,
    )?;
    Ok(out.status.success())
}

fn checkout_from(
    repo: &RepoInfo,
    name: String,
    entry: WorktreeEntry,
    snapshot: Option<String>,
    warning: Option<String>,
) -> WorktreeCheckout {
    let agent_root = if repo.prefix.as_os_str().is_empty() {
        entry.workdir.clone()
    } else {
        entry.workdir.join(&repo.prefix)
    };
    WorktreeCheckout {
        name,
        branch: entry.branch,
        workdir: entry.workdir,
        agent_root,
        snapshot,
        common_dir: repo.common_dir.clone(),
        warning,
    }
}

/// Creates or reuses the worktree named `name` for `project_root`.
///
/// Resolution order: a worktree already managed at
/// `<common-dir>/shuvarie/worktrees/<name>`; a branch `<name>` or
/// `shuvarie/<name>` checked out in some worktree; a worktree whose checkout
/// directory is named `<name>`; the main worktree itself. When nothing
/// matches, a new worktree is created at the managed directory on branch
/// `shuvarie/<name>`, checked out clean at `HEAD`. Ambiguous matches (two
/// different worktrees claiming the name) are an error.
pub fn ensure(project_root: &Path, name: &str) -> Result<WorktreeCheckout, String> {
    validate_name(name)?;
    let repo = discover(project_root).ok_or_else(|| {
        format!(
            "`{}` is not inside a git repository with a work tree; --worktree needs one",
            project_root.display()
        )
    })?;
    let entries = list_worktrees(&repo.common_dir)?;
    let managed_dir = canonical(
        &repo
            .common_dir
            .join(MANAGED_DIR)
            .join(WORKTREES_SUBDIR)
            .join(dir_component(name)),
    );

    // 1. A worktree already managed at the canonical managed directory.
    if let Some(entry) = entries
        .iter()
        .find(|entry| entry.workdir == managed_dir)
        .cloned()
    {
        return Ok(checkout_from(&repo, name.to_string(), entry, None, None));
    }

    // 2. A branch named `name` or `shuvarie/<name>`.
    let mut branch_matches: Vec<WorktreeEntry> = Vec::new();
    for candidate in [name.to_string(), format!("shuvarie/{name}")] {
        if let Some(entry) = entries
            .iter()
            .find(|entry| entry.branch.as_deref() == Some(candidate.as_str()))
            && !branch_matches
                .iter()
                .any(|existing| existing.workdir == entry.workdir)
        {
            branch_matches.push(WorktreeEntry {
                workdir: entry.workdir.clone(),
                branch: entry.branch.clone(),
            });
        }
    }
    if branch_matches.len() > 1 {
        let dirs: Vec<String> = branch_matches
            .iter()
            .map(|entry| entry.workdir.display().to_string())
            .collect();
        return Err(format!(
            "worktree name `{name}` is ambiguous: it matches branches checked out at {}",
            dirs.join(", ")
        ));
    }
    if let Some(entry) = branch_matches.pop() {
        return Ok(checkout_from(&repo, name.to_string(), entry, None, None));
    }

    // 3. A worktree whose checkout directory basename matches `name`.
    let wanted_dir = dir_component(name);
    let dir_matches: Vec<&WorktreeEntry> = entries
        .iter()
        .filter(|entry| {
            entry
                .workdir
                .file_name()
                .is_some_and(|base| base.to_string_lossy() == wanted_dir.as_str())
        })
        .collect();
    if dir_matches.len() > 1 {
        let dirs: Vec<String> = dir_matches
            .iter()
            .map(|entry| entry.workdir.display().to_string())
            .collect();
        return Err(format!(
            "worktree name `{name}` is ambiguous: it matches checkouts at {}",
            dirs.join(", ")
        ));
    }
    if let Some(entry) = dir_matches.first() {
        return Ok(checkout_from(
            &repo,
            name.to_string(),
            (*entry).clone(),
            None,
            None,
        ));
    }

    // 4. The main worktree itself (`main`, or its branch/directory name).
    if let Some(main) = entries.first().cloned() {
        let main_dir_name = main
            .workdir
            .file_name()
            .map(|base| base.to_string_lossy().into_owned());
        let matches_main = name == "main"
            || main.branch.as_deref() == Some(name)
            || main_dir_name.as_deref() == Some(name)
            || main_dir_name.as_deref() == Some(wanted_dir.as_str());
        if matches_main {
            return Ok(checkout_from(&repo, name.to_string(), main, None, None));
        }
    }

    // 5. Create: branch `shuvarie/<name>`, clean at HEAD.
    let branch = format!("shuvarie/{name}");
    let head_exists = git_output(
        &repo.workdir,
        &["rev-parse", "--verify", "--quiet", "HEAD"],
        None,
    )?
    .status
    .success();
    if !head_exists {
        return Err(format!(
            "cannot create worktree `{name}`: the repository has no commits yet (create an initial commit first)"
        ));
    }
    if branch_exists(&repo.common_dir, &branch)? {
        // Branch exists but is not checked out anywhere (step 2 would have
        // matched it): attach a worktree to it.
        add_worktree(&repo, &managed_dir, None, Some(&branch), None)?;
    } else {
        add_worktree(
            &repo,
            &managed_dir,
            Some(&format!("shuvarie/{name}")),
            None,
            Some("HEAD"),
        )?;
    }
    let entries = list_worktrees(&repo.common_dir)?;
    let entry = entries
        .into_iter()
        .find(|entry| entry.workdir == canonical(&managed_dir))
        .ok_or_else(|| format!("worktree `{name}` was created but is not registered"))?;
    let warning = init_submodules(&canonical(&managed_dir));
    let mut checkout = checkout_from(&repo, name.to_string(), entry, None, warning);
    std::fs::create_dir_all(&checkout.agent_root).map_err(|e| {
        format!(
            "could not create the project subdirectory in the worktree ({}): {e}",
            checkout.agent_root.display()
        )
    })?;
    checkout.agent_root = canonical(&checkout.agent_root);
    Ok(checkout)
}

/// Creates an isolated worktree forked from the caller's *current* state
/// (HEAD plus uncommitted tracked changes and untracked non-ignored files)
/// and returns it, with `snapshot` set to the base commit the fork's changes
/// are measured from.
///
/// `label` should be unique per fork (the caller passes a short id); it
/// becomes branch `shuvarie/subagent-<label>` and the managed directory
/// `subagent-<label>`.
pub fn fork(caller_root: &Path, label: &str) -> Result<WorktreeCheckout, String> {
    let repo = discover(caller_root).ok_or_else(|| {
        format!(
            "`{}` is not inside a git repository with a work tree; a forked subagent needs one",
            caller_root.display()
        )
    })?;
    let snapshot = snapshot_commit(&repo)?;
    let dir_name = format!("subagent-{}", dir_component(label));
    let branch = format!("shuvarie/{dir_name}");
    let managed_dir = canonical(
        &repo
            .common_dir
            .join(MANAGED_DIR)
            .join(WORKTREES_SUBDIR)
            .join(&dir_name),
    );
    add_worktree(&repo, &managed_dir, Some(&branch), None, Some(&snapshot))?;
    let entries = list_worktrees(&repo.common_dir)?;
    let entry = entries
        .into_iter()
        .find(|entry| entry.workdir == managed_dir)
        .ok_or_else(|| "forked worktree was created but is not registered".to_string())?;
    let warning = init_submodules(&managed_dir);
    let mut checkout = checkout_from(&repo, dir_name, entry, Some(snapshot), warning);
    std::fs::create_dir_all(&checkout.agent_root).map_err(|e| {
        format!(
            "could not create the project subdirectory in the forked worktree ({}): {e}",
            checkout.agent_root.display()
        )
    })?;
    checkout.agent_root = canonical(&checkout.agent_root);
    Ok(checkout)
}

/// Creates a snapshot commit of the worktree's current state (HEAD plus
/// uncommitted and untracked non-ignored changes) using a temporary index,
/// leaving the repository's own index and working tree untouched.
///
/// Returns `HEAD` itself when the working tree is clean, so a clean fork
/// branches directly from `HEAD` instead of adding a redundant commit. An
/// unborn repository (no `HEAD`) gets a root snapshot commit so forks work
/// before the first commit.
pub fn snapshot_commit(repo: &RepoInfo) -> Result<String, String> {
    let workdir = &repo.workdir;
    let index_path = git_text(
        workdir,
        &["rev-parse", "--path-format=absolute", "--git-path", "index"],
        None,
    )?;
    let tmpdir = tempfile::Builder::new()
        .prefix("shuvarie-index-")
        .tempdir()
        .map_err(|e| format!("could not create a temporary index directory: {e}"))?;
    let tmp_index = tmpdir.path().join("index");
    let original_index = PathBuf::from(index_path.trim());
    if original_index.is_file() {
        std::fs::copy(&original_index, &tmp_index)
            .map_err(|e| format!("could not copy the repository index: {e}"))?;
    }
    // When the repository has no index yet, `GIT_INDEX_FILE` must point at a
    // path that does not exist: an empty file is not a valid index.
    let index_str = tmp_index.to_string_lossy().into_owned();
    let env = [("GIT_INDEX_FILE", index_str.as_str())];
    git_ok(workdir, &["add", "-A"], Some(&env))?;
    let tree = git_text(workdir, &["write-tree"], Some(&env))?;
    let tree = tree.trim().to_string();

    let head = git_output(workdir, &["rev-parse", "--verify", "--quiet", "HEAD"], None)?
        .status
        .success()
        .then(|| {
            git_text(workdir, &["rev-parse", "HEAD"], None).map(|head| head.trim().to_string())
        })
        .transpose()?;
    if let Some(head) = &head {
        let head_tree = git_text(workdir, &["rev-parse", "HEAD^{tree}"], None)?;
        if head_tree.trim() == tree {
            return Ok(head.clone());
        }
    }

    let mut args: Vec<String> = vec!["commit-tree".to_string(), tree];
    if let Some(head) = &head {
        args.push("-p".to_string());
        args.push(head.clone());
    }
    args.push("-m".to_string());
    args.push("shuvarie worktree snapshot".to_string());
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let commit = git_with_identity(workdir, &args)?;
    Ok(commit.trim().to_string())
}

/// `git worktree add`: creates a linked worktree at `managed_dir`.
/// `new_branch: Some(..)` creates that branch at `start` (default `HEAD`);
/// `attach_branch: Some(..)` checks out an existing branch.
fn add_worktree(
    repo: &RepoInfo,
    managed_dir: &Path,
    new_branch: Option<&str>,
    attach_branch: Option<&str>,
    start: Option<&str>,
) -> Result<(), String> {
    if managed_dir.exists() {
        let empty = std::fs::read_dir(managed_dir)
            .map(|mut dir| dir.next().is_none())
            .unwrap_or(false);
        if !empty {
            return Err(format!(
                "worktree destination {} already exists and is not an empty directory",
                managed_dir.display()
            ));
        }
    }
    if let Some(parent) = managed_dir.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("could not create {}: {e}", parent.display()))?;
    }
    let dir = managed_dir.to_string_lossy().into_owned();
    let mut args: Vec<String> = vec!["worktree".to_string(), "add".to_string()];
    if let Some(branch) = new_branch {
        args.push("-b".to_string());
        args.push(branch.to_string());
    }
    args.push(dir);
    if let Some(branch) = attach_branch {
        args.push(branch.to_string());
    } else {
        args.push(start.unwrap_or("HEAD").to_string());
    }
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    git_ok(&repo.common_dir, &args, None).map(drop)
}

/// Runs `git submodule update --init --recursive` in a fresh checkout when
/// the repository has submodules. Failure is returned as a warning (the
/// worktree is still usable, just without initialized submodules).
fn init_submodules(workdir: &Path) -> Option<String> {
    if !workdir.join(".gitmodules").is_file() {
        return None;
    }
    match git_output(
        workdir,
        &["submodule", "update", "--init", "--recursive"],
        None,
    ) {
        Ok(out) if out.status.success() => None,
        Ok(out) => Some(format!(
            "submodule initialization failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        )),
        Err(error) => Some(format!("submodule initialization failed: {error}")),
    }
}

/// Commits every change in the worktree (`git add -A`, then `git commit`) on
/// its branch. Returns the new `HEAD` commit, or `None` when the worktree
/// has no changes to commit.
pub fn commit_all(checkout: &WorktreeCheckout, message: &str) -> Result<Option<String>, String> {
    commit_all_at(&checkout.workdir, message)
}

/// [`commit_all`] against any checkout directory (a linked worktree's root or
/// a main checkout), without needing a [`WorktreeCheckout`].
pub fn commit_all_at(workdir: &Path, message: &str) -> Result<Option<String>, String> {
    git_ok(workdir, &["add", "-A"], None)?;
    let diff = git_output(workdir, &["diff", "--cached", "--quiet"], None)?;
    if diff.status.success() {
        return Ok(None);
    }
    if diff.status.code() != Some(1) {
        return Err(format!(
            "git diff --cached failed: {}",
            String::from_utf8_lossy(&diff.stderr).trim()
        ));
    }
    git_with_identity(
        workdir,
        &["-c", "commit.gpgsign=false", "commit", "-q", "-m", message],
    )?;
    let head = git_text(workdir, &["rev-parse", "HEAD"], None)?;
    Ok(Some(head.trim().to_string()))
}

/// The checked-out branch at `workdir`, or `None` when `HEAD` is detached or
/// unreadable.
pub fn branch_of(workdir: &Path) -> Option<String> {
    let out = git_output(
        workdir,
        &["symbolic-ref", "--quiet", "--short", "HEAD"],
        None,
    )
    .ok()?;
    if !out.status.success() {
        return None;
    }
    let name = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (!name.is_empty()).then_some(name)
}

/// The best common ancestor of two commits, as an error when they share no
/// history.
pub fn merge_base(workdir: &Path, a: &str, b: &str) -> Result<String, String> {
    let text = git_text(workdir, &["merge-base", a, b], None)
        .map_err(|e| format!("could not find a common ancestor: {e}"))?;
    let base = text.trim().to_string();
    if base.is_empty() {
        return Err("could not find a common ancestor".into());
    }
    Ok(base)
}

/// What [`apply_to_main`] did.
#[derive(Debug, Clone)]
pub struct Applied {
    /// The worktree's checked-out branch, when it has one.
    pub branch: Option<String>,
    /// The commit the worktree diverged from the main checkout's `HEAD`.
    pub base: String,
    /// The worktree `HEAD` whose change set was applied.
    pub commit: String,
    /// The diffstat of the applied change set.
    pub stat: String,
}

/// Applies a worktree agent's changes back to the project's main checkout.
///
/// The worktree's pending changes are committed first (so the change set is
/// `merge-base..HEAD`, not loose files), then everything its branch has since it
/// diverged from the main checkout's `HEAD` is applied to `project_root`'s
/// working tree (`git apply --binary`, falling back to a three-way apply).
/// Returns `Ok(None)` when the worktree matches the main checkout (nothing to
/// apply).
///
/// `agent_root` is the directory the agent runs in (the worktree checkout or a
/// subdirectory of it); `project_root` is the main checkout's project directory.
pub fn apply_to_main(agent_root: &Path, project_root: &Path) -> Result<Option<Applied>, String> {
    let source = discover(agent_root)
        .ok_or_else(|| format!("`{}` is not inside a git repository", agent_root.display()))?;
    let target = discover(project_root).ok_or_else(|| {
        format!(
            "`{}` is not inside a git repository",
            project_root.display()
        )
    })?;
    if source.workdir == target.workdir {
        return Err("this tab is in the main worktree; there is no worktree to apply".into());
    }
    commit_all_at(&source.workdir, "shuvarie worktree changes")?;
    let worktree_head = head(&source.workdir)?;
    let main_head = head(&target.workdir)?;
    let base = merge_base(&source.workdir, &worktree_head, &main_head)?;
    if worktree_head == base {
        return Ok(None);
    }
    let patch = diff_binary(&source.workdir, &base, &worktree_head)?;
    if patch.is_empty() {
        return Ok(None);
    }
    // Applying a change set whose result the main checkout already holds (a
    // second `/worktree apply` with no new worktree edits) is a no-op, not a
    // second commit: a reverse check that succeeds means it is already there.
    let already = git_output_with_stdin(
        &target.workdir,
        &[
            "apply",
            "--reverse",
            "--check",
            "--binary",
            "--whitespace=nowarn",
            "-",
        ],
        &patch,
    )?;
    if already.status.success() {
        return Ok(None);
    }
    let stat = diffstat(&source.workdir, &base, &worktree_head);
    apply_patch(project_root, &patch)?;
    Ok(Some(Applied {
        branch: branch_of(&source.workdir),
        base,
        commit: worktree_head,
        stat,
    }))
}

/// The binary patch between two commits in a checkout.
pub fn diff_binary(workdir: &Path, from: &str, to: &str) -> Result<Vec<u8>, String> {
    let out = git_output(workdir, &["diff", "--binary", from, to], None)?;
    if !out.status.success() {
        return Err(format!(
            "git diff failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(out.stdout)
}

/// The checkout's current `HEAD` commit id.
pub fn head(workdir: &Path) -> Result<String, String> {
    let head = git_text(workdir, &["rev-parse", "HEAD"], None)?;
    Ok(head.trim().to_string())
}

/// A one-line-per-file diffstat between two commits.
pub fn diffstat(workdir: &Path, from: &str, to: &str) -> String {
    git_text(workdir, &["diff", "--stat", from, to], None)
        .map(|text| text.trim().to_string())
        .unwrap_or_default()
}

/// Applies a binary patch to the working tree at `target_root` (the caller's
/// workspace). Tries a plain apply first, then a three-way apply (which
/// leaves conflict markers on overlap). Returns git's stderr on failure.
pub fn apply_patch(target_root: &Path, patch: &[u8]) -> Result<(), String> {
    if patch.is_empty() {
        return Ok(());
    }
    let repo = discover(target_root).ok_or_else(|| {
        format!(
            "`{}` is not inside a git repository; cannot apply worktree changes",
            target_root.display()
        )
    })?;
    let workdir = &repo.workdir;
    let first = git_output_with_stdin(
        workdir,
        &["apply", "--binary", "--whitespace=nowarn", "-"],
        patch,
    )?;
    if first.status.success() {
        return Ok(());
    }
    let second = git_output_with_stdin(
        workdir,
        &["apply", "--3way", "--binary", "--whitespace=nowarn", "-"],
        patch,
    )?;
    if second.status.success() {
        return Ok(());
    }
    let plain_err = String::from_utf8_lossy(&first.stderr).trim().to_string();
    let merge_err = String::from_utf8_lossy(&second.stderr).trim().to_string();
    Err(format!(
        "patch did not apply cleanly (plain: {plain_err}; 3-way: {merge_err})"
    ))
}

/// Removes a linked worktree (discarding its checkout) and, when
/// `delete_branch`, its attached branch.
pub fn remove(checkout: &WorktreeCheckout, delete_branch: bool) -> Result<(), String> {
    let dir = checkout.workdir.to_string_lossy().into_owned();
    let out = git_output(
        &checkout.common_dir,
        &["worktree", "remove", "--force", &dir],
        None,
    )?;
    if !out.status.success() {
        // The directory may already be gone or unregistered: remove what is
        // left and prune the registration.
        let _ = std::fs::remove_dir_all(&checkout.workdir);
        let _ = git_output(&checkout.common_dir, &["worktree", "prune"], None);
    }
    if delete_branch && let Some(branch) = &checkout.branch {
        let _ = git_output(&checkout.common_dir, &["branch", "-D", branch], None);
    }
    Ok(())
}

/// Runs `git -C cwd args` and returns stdout as trimmed text.
fn git_text(cwd: &Path, args: &[&str], env: Option<&[(&str, &str)]>) -> Result<String, String> {
    let out = git_output(cwd, args, env)?;
    if !out.status.success() {
        return Err(format!(
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Runs a git command that must succeed, returning stdout bytes.
fn git_ok(cwd: &Path, args: &[&str], env: Option<&[(&str, &str)]>) -> Result<Vec<u8>, String> {
    let out = git_output(cwd, args, env)?;
    if !out.status.success() {
        return Err(format!(
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(out.stdout)
}

fn git_output(cwd: &Path, args: &[&str], env: Option<&[(&str, &str)]>) -> Result<Output, String> {
    let mut cmd = Command::new("git");
    cmd.arg("-C")
        .arg(cwd)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // Never let a git operation block on an interactive credential prompt.
    cmd.env("GIT_TERMINAL_PROMPT", "0");
    if let Some(env) = env {
        for (key, value) in env {
            cmd.env(key, value);
        }
    }
    cmd.output()
        .map_err(|e| format!("git {}: {e}", args.join(" ")))
}

fn git_output_with_stdin(cwd: &Path, args: &[&str], stdin: &[u8]) -> Result<Output, String> {
    let mut cmd = Command::new("git");
    cmd.arg("-C")
        .arg(cwd)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    cmd.env("GIT_TERMINAL_PROMPT", "0");
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("git {}: {e}", args.join(" ")))?;
    if let Some(mut sin) = child.stdin.take() {
        let _ = sin.write_all(stdin);
    }
    child
        .wait_with_output()
        .map_err(|e| format!("git {}: {e}", args.join(" ")))
}

/// Runs a commit-producing git command with a fallback author/committer
/// identity when the repository config does not provide one.
fn git_with_identity(cwd: &Path, args: &[&str]) -> Result<String, String> {
    let has_identity = git_output(cwd, &["config", "user.name"], None)
        .ok()
        .is_some_and(|out| out.status.success() && !out.stdout.trim_ascii().is_empty())
        && git_output(cwd, &["config", "user.email"], None)
            .ok()
            .is_some_and(|out| out.status.success() && !out.stdout.trim_ascii().is_empty());
    let env: [(&str, &str); 4] = [
        ("GIT_AUTHOR_NAME", FALLBACK_NAME),
        ("GIT_AUTHOR_EMAIL", FALLBACK_EMAIL),
        ("GIT_COMMITTER_NAME", FALLBACK_NAME),
        ("GIT_COMMITTER_EMAIL", FALLBACK_EMAIL),
    ];
    let env = if has_identity { &[][..] } else { &env[..] };
    let out = git_output(cwd, args, (!env.is_empty()).then_some(env))?;
    if !out.status.success() {
        return Err(format!(
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn git(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .env("GIT_TERMINAL_PROMPT", "0")
            .output()
            .expect("git runs");
        assert!(
            out.status.success(),
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    fn repo(name: &str) -> tempfile::TempDir {
        let dir = tempfile::Builder::new()
            .prefix(&format!("shuvarie-worktree-{name}-"))
            .tempdir()
            .unwrap();
        let path = dir.path();
        git(path, &["init", "-q"]);
        git(path, &["config", "user.name", "shuvarie"]);
        git(path, &["config", "user.email", "shuvarie@example.invalid"]);
        git(path, &["config", "commit.gpgsign", "false"]);
        std::fs::write(path.join("a.txt"), "one\n").unwrap();
        git(path, &["add", "--all"]);
        git(path, &["commit", "-qm", "init"]);
        dir
    }

    #[test]
    fn ensure_creates_a_clean_managed_worktree_on_the_prefixed_branch() {
        let dir = repo("ensure");
        let root = dir.path().canonicalize().unwrap();
        let checkout = ensure(&root, "topic").unwrap();
        assert_eq!(checkout.branch.as_deref(), Some("shuvarie/topic"));
        assert_eq!(checkout.agent_root, checkout.workdir);
        assert!(
            checkout
                .workdir
                .starts_with(root.join(".git/shuvarie/worktrees"))
        );
        assert_eq!(
            std::fs::read_to_string(checkout.workdir.join("a.txt")).unwrap(),
            "one\n"
        );
        assert!(
            git(&checkout.workdir, &["status", "--porcelain"])
                .trim()
                .is_empty(),
            "a new worktree starts clean"
        );
        // The main checkout stays untouched.
        assert!(git(&root, &["status", "--porcelain"]).trim().is_empty());

        // Asking again reuses the same worktree.
        let again = ensure(&root, "topic").unwrap();
        assert_eq!(again.workdir, checkout.workdir);
        assert_eq!(again.branch.as_deref(), Some("shuvarie/topic"));
    }

    #[test]
    fn ensure_maps_a_subdirectory_project_into_the_worktree() {
        let dir = repo("subdir");
        let root = dir.path().canonicalize().unwrap();
        std::fs::create_dir_all(root.join("pkg/src")).unwrap();
        std::fs::write(root.join("pkg/src/lib.rs"), "lib\n").unwrap();
        git(&root, &["add", "--all"]);
        git(&root, &["commit", "-qm", "subdir"]);

        let checkout = ensure(&root.join("pkg"), "sub").unwrap();
        assert_eq!(checkout.agent_root, checkout.workdir.join("pkg"));
        assert_eq!(
            std::fs::read_to_string(checkout.agent_root.join("src/lib.rs")).unwrap(),
            "lib\n"
        );

        // And the same project rooted at the repository root has no prefix.
        let top = ensure(&root, "top").unwrap();
        assert_eq!(top.agent_root, top.workdir);
    }

    #[test]
    fn ensure_rejects_a_non_repository() {
        let dir = tempfile::tempdir().unwrap();
        let err = ensure(dir.path(), "x").unwrap_err();
        assert!(err.contains("not inside a git repository"), "{err}");
    }

    #[test]
    fn ensure_treats_the_main_worktree_name_as_the_main_checkout() {
        let dir = repo("main");
        let root = dir.path().canonicalize().unwrap();
        let checkout = ensure(&root, "main").unwrap();
        assert_eq!(checkout.workdir, root);
        assert_eq!(checkout.agent_root, root);
    }

    #[test]
    fn fork_carries_dirty_state_in_a_snapshot_commit() {
        let dir = repo("fork");
        let root = dir.path().canonicalize().unwrap();
        // Dirty the caller: modified tracked file, a deletion, and an
        // untracked file; an ignored file must not travel.
        std::fs::write(root.join("b.txt"), "gone\n").unwrap();
        git(&root, &["add", "--all"]);
        git(&root, &["commit", "-qm", "add b"]);
        std::fs::write(root.join("a.txt"), "two\n").unwrap();
        std::fs::remove_file(root.join("b.txt")).unwrap();
        std::fs::write(root.join("new.txt"), "untracked\n").unwrap();
        std::fs::write(root.join(".gitignore"), "*.log\n").unwrap();
        std::fs::write(root.join("noise.log"), "ignored\n").unwrap();

        let checkout = fork(&root, "abc123").unwrap();
        assert_eq!(checkout.branch.as_deref(), Some("shuvarie/subagent-abc123"));
        assert!(checkout.snapshot.is_some());
        assert_eq!(
            std::fs::read_to_string(checkout.workdir.join("a.txt")).unwrap(),
            "two\n"
        );
        assert!(!checkout.workdir.join("b.txt").exists(), "deletion carried");
        assert_eq!(
            std::fs::read_to_string(checkout.workdir.join("new.txt")).unwrap(),
            "untracked\n"
        );
        assert!(
            !checkout.workdir.join("noise.log").exists(),
            "ignored excluded"
        );
        assert!(
            git(&checkout.workdir, &["status", "--porcelain"])
                .trim()
                .is_empty(),
            "the fork starts clean"
        );
        // The caller's worktree and index are untouched.
        assert_eq!(
            std::fs::read_to_string(root.join("a.txt")).unwrap(),
            "two\n"
        );
        assert!(root.join("new.txt").exists());
    }

    #[test]
    fn fork_of_a_clean_tree_starts_at_head_without_a_snapshot_commit() {
        let dir = repo("clean-fork");
        let root = dir.path().canonicalize().unwrap();
        let head = git(&root, &["rev-parse", "HEAD"]).trim().to_string();
        let checkout = fork(&root, "clean").unwrap();
        assert_eq!(checkout.snapshot.as_deref(), Some(head.as_str()));
        let fork_head = git(&checkout.workdir, &["rev-parse", "HEAD"])
            .trim()
            .to_string();
        assert_eq!(fork_head, head);
    }

    /// A fork made from inside a linked worktree (a `--worktree` agent or a
    /// forked subagent that spawns its own subagent) discovers the shared
    /// common dir, snapshots the caller worktree's state, and integrates back
    /// into that worktree — not the main checkout.
    #[test]
    fn fork_from_a_linked_worktree_uses_the_shared_repository() {
        let dir = repo("nested");
        let root = dir.path().canonicalize().unwrap();
        let parent = ensure(&root, "topic").unwrap();
        // Dirty the linked worktree.
        std::fs::write(parent.agent_root.join("a.txt"), "from-parent\n").unwrap();

        let nested = fork(&parent.agent_root, "n1").unwrap();
        assert_eq!(
            std::fs::read_to_string(nested.agent_root.join("a.txt")).unwrap(),
            "from-parent\n",
            "the nested fork carries the caller's uncommitted change"
        );
        let nested_repo = discover(&nested.agent_root).unwrap();
        assert_eq!(nested_repo.common_dir, root.join(".git"));

        let snapshot = nested.snapshot.clone().unwrap();
        std::fs::write(nested.agent_root.join("a.txt"), "from-child\n").unwrap();
        let commit = commit_all(&nested, "child").unwrap().unwrap();
        let patch = diff_binary(&nested.workdir, &snapshot, &commit).unwrap();
        apply_patch(&parent.agent_root, &patch).unwrap();
        assert_eq!(
            std::fs::read_to_string(parent.agent_root.join("a.txt")).unwrap(),
            "from-child\n"
        );
        assert_eq!(
            std::fs::read_to_string(root.join("a.txt")).unwrap(),
            "one\n",
            "the main checkout is untouched"
        );
    }

    #[test]
    fn fork_works_in_a_repository_without_commits() {
        let dir = tempfile::Builder::new()
            .prefix("shuvarie-worktree-unborn-")
            .tempdir()
            .unwrap();
        let root = dir.path().canonicalize().unwrap();
        git(&root, &["init", "-q"]);
        git(&root, &["config", "user.name", "shuvarie"]);
        git(&root, &["config", "user.email", "shuvarie@example.invalid"]);
        std::fs::write(root.join("a.txt"), "unborn\n").unwrap();

        let checkout = fork(&root, "unborn").unwrap();
        assert!(checkout.snapshot.is_some());
        assert_eq!(
            std::fs::read_to_string(checkout.workdir.join("a.txt")).unwrap(),
            "unborn\n"
        );
        assert!(
            git(&checkout.workdir, &["status", "--porcelain"])
                .trim()
                .is_empty()
        );
    }

    #[test]
    fn commit_diff_and_apply_move_a_forks_changes_back_to_the_caller() {
        let dir = repo("integrate");
        let root = dir.path().canonicalize().unwrap();
        let checkout = fork(&root, "work").unwrap();
        let snapshot = checkout.snapshot.clone().unwrap();

        // The fork edits a tracked file and adds a new one.
        std::fs::write(checkout.workdir.join("a.txt"), "changed\n").unwrap();
        std::fs::write(checkout.workdir.join("added.txt"), "added\n").unwrap();
        let commit = commit_all(&checkout, "subagent changes").unwrap().unwrap();
        let patch = diff_binary(&checkout.workdir, &snapshot, &commit).unwrap();
        assert!(!diffstat(&checkout.workdir, &snapshot, &commit).is_empty());

        // A second commit_all with no changes reports None.
        assert_eq!(commit_all(&checkout, "nothing").unwrap(), None);

        apply_patch(&root, &patch).unwrap();
        assert_eq!(
            std::fs::read_to_string(root.join("a.txt")).unwrap(),
            "changed\n"
        );
        assert_eq!(
            std::fs::read_to_string(root.join("added.txt")).unwrap(),
            "added\n"
        );
    }

    #[test]
    fn apply_patch_reports_a_conflict_rather_than_overwriting() {
        let dir = repo("conflict");
        let root = dir.path().canonicalize().unwrap();
        let checkout = fork(&root, "conflict").unwrap();
        let snapshot = checkout.snapshot.clone().unwrap();
        std::fs::write(checkout.workdir.join("a.txt"), "fork version\n").unwrap();
        let commit = commit_all(&checkout, "fork").unwrap().unwrap();
        let patch = diff_binary(&checkout.workdir, &snapshot, &commit).unwrap();

        // The caller changes the same line meanwhile.
        std::fs::write(root.join("a.txt"), "caller version\n").unwrap();
        let err = apply_patch(&root, &patch).unwrap_err();
        assert!(
            err.contains("did not apply cleanly"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn remove_discards_the_checkout_and_its_branch() {
        let dir = repo("remove");
        let root = dir.path().canonicalize().unwrap();
        let checkout = fork(&root, "gone").unwrap();
        std::fs::write(checkout.workdir.join("a.txt"), "dirty\n").unwrap();
        remove(&checkout, true).unwrap();
        assert!(!checkout.workdir.exists());
        let branches = git(&root, &["branch", "--list"]);
        assert!(
            !branches.contains("shuvarie/subagent-gone"),
            "branch should be deleted: {branches}"
        );
        let list = git(&root, &["worktree", "list"]);
        assert!(
            !list.contains("subagent-gone"),
            "registration should be gone: {list}"
        );
    }

    #[test]
    fn apply_to_main_commits_the_worktree_and_applies_its_changes() {
        let dir = repo("apply-main");
        let root = dir.path().canonicalize().unwrap();
        let checkout = ensure(&root, "topic").unwrap();
        std::fs::write(checkout.agent_root.join("a.txt"), "topic\n").unwrap();
        let applied = apply_to_main(&checkout.agent_root, &root)
            .unwrap()
            .expect("there are changes to apply");
        assert_eq!(applied.branch.as_deref(), Some("shuvarie/topic"));
        assert!(!applied.stat.is_empty(), "diffstat should name the change");
        assert!(!applied.commit.is_empty());
        assert_eq!(
            std::fs::read_to_string(root.join("a.txt")).unwrap(),
            "topic\n"
        );
        assert!(
            git(&checkout.workdir, &["status", "--porcelain"])
                .trim()
                .is_empty(),
            "the worktree's pending changes were committed"
        );
        // Applying again has nothing new to apply.
        assert!(
            apply_to_main(&checkout.agent_root, &root)
                .unwrap()
                .is_none()
        );

        // The main worktree itself has nothing to apply.
        let err = apply_to_main(&root, &root).unwrap_err();
        assert!(err.contains("main worktree"), "{err}");
    }

    #[test]
    fn apply_to_main_reports_a_conflict_rather_than_overwriting() {
        let dir = repo("apply-main-conflict");
        let root = dir.path().canonicalize().unwrap();
        let checkout = ensure(&root, "clash").unwrap();
        std::fs::write(checkout.agent_root.join("a.txt"), "worktree\n").unwrap();
        // The main checkout changes the same line meanwhile.
        std::fs::write(root.join("a.txt"), "main\n").unwrap();
        let err = apply_to_main(&checkout.agent_root, &root).unwrap_err();
        assert!(err.contains("did not apply cleanly"), "{err}");
    }
}
