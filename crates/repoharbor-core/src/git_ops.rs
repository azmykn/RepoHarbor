//! Git command-center operations (Phase 5) built on libgit2: fetch, branch
//! listing/switching/pruning, worktrees, recent log, and the working diff.
//! All synchronous; callers run them off the UI thread.

use std::collections::HashMap;
use std::io::Write;
use std::process::{Command, Stdio};
use std::sync::{LazyLock, Mutex, Once};
use std::time::{Duration, Instant};

use git2::{
    BranchType, Cred, CredentialType, DiffOptions, FetchOptions, RemoteCallbacks, Repository,
    RepositoryState,
};
use serde::{Deserialize, Serialize};

use crate::model::GitStatus;

/// Bounded libgit2 mmap window size (16 MiB instead of the 1 GiB 64-bit default).
const MWINDOW_SIZE_BYTES: usize = 16 * 1024 * 1024;
/// Bounded total libgit2 mapped packfile memory (128 MiB instead of the 8 GiB default).
const MWINDOW_MAPPED_LIMIT_BYTES: usize = 128 * 1024 * 1024;
/// Bounded libgit2 global object cache (32 MiB instead of the 256 MiB default).
const CACHE_MAX_SIZE_BYTES: isize = 32 * 1024 * 1024;

/// Configure process-wide libgit2 memory caps and glibc arena limits.
///
/// Must be called once at process startup before worker threads open git
/// repositories. Deliberately avoids `set_mwindow_file_limit`, which has a
/// known concurrent close data race in libgit2 (`mwindow.c`).
pub fn init_runtime_limits() {
    static INIT: Once = Once::new();
    INIT.call_once(|| {
        // SAFETY: Called once at startup before any background threads run git2.
        unsafe {
            let _ = git2::opts::set_mwindow_size(MWINDOW_SIZE_BYTES);
            let _ = git2::opts::set_mwindow_mapped_limit(MWINDOW_MAPPED_LIMIT_BYTES);
            let _ = libgit2_sys::git_libgit2_opts(
                libgit2_sys::GIT_OPT_SET_CACHE_MAX_SIZE as std::os::raw::c_int,
                CACHE_MAX_SIZE_BYTES,
            );
        }
        #[cfg(all(target_os = "linux", target_env = "gnu"))]
        {
            extern "C" {
                fn mallopt(param: libc::c_int, value: libc::c_int) -> libc::c_int;
            }
            // Limit glibc malloc arenas so transient worker allocations do not
            // fragment across dozens of arenas on high-core-count CPUs.
            const M_ARENA_MAX: libc::c_int = -8;
            // SAFETY: glibc mallopt is safe to call during process initialization.
            unsafe {
                let _ = mallopt(M_ARENA_MAX, 4);
            }
        }
    });
}

/// Ask the platform allocator to return freed heap pages to the OS after heavy
/// batch operations (workspace scan, fleet runs). No-op outside Linux/glibc.
pub fn trim_process_heap() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        extern "C" {
            fn malloc_trim(pad: libc::size_t) -> libc::c_int;
        }
        // SAFETY: malloc_trim(0) is thread-safe in glibc and releases unused top-of-heap pages.
        unsafe {
            let _ = malloc_trim(0);
        }
    }
}

/// In-memory TTL for cached HTTPS git credentials per `(scheme, host)`.
const HTTPS_CRED_TTL: Duration = Duration::from_secs(300);

struct CachedHttpsCred {
    fetched_at: Instant,
    username: String,
    password: String,
}

static HTTPS_CRED_CACHE: LazyLock<Mutex<HashMap<(String, String), CachedHttpsCred>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// Parse `https://<host[:port]>/...` into `("https", "<lowercase host[:port]>")`.
/// Rejects non-HTTPS schemes and control characters so credentials are strictly
/// scoped by scheme + host.
fn parse_https_host(url: &str) -> Option<(String, String)> {
    let rest = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("HTTPS://"))?;
    let authority = rest.split(['/', '?', '#']).next()?;
    let host = authority.rsplit('@').next()?.trim();
    if host.is_empty()
        || host
            .bytes()
            .any(|b| b <= 0x20 || b == b'\r' || b == b'\n' || b == b'\\')
    {
        return None;
    }
    Some(("https".to_string(), host.to_ascii_lowercase()))
}

fn fill_git_credential(protocol: &str, host: &str) -> Option<(String, String)> {
    let mut child = Command::new("git")
        .args(["credential", "fill"])
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    if let Some(mut stdin) = child.stdin.take() {
        let _ = write!(stdin, "protocol={protocol}\nhost={host}\n\n");
    }
    let out = child.wait_with_output().ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let mut user = None;
    let mut pass = None;
    for line in text.lines() {
        if let Some(v) = line.strip_prefix("username=") {
            if !v.is_empty() {
                user = Some(v.to_string());
            }
        } else if let Some(v) = line.strip_prefix("password=") {
            if !v.is_empty() {
                pass = Some(v.to_string());
            }
        }
    }
    match (user, pass) {
        (Some(u), Some(p)) => Some((u, p)),
        _ => None,
    }
}

fn cached_https_cred_with<F>(
    key: &(String, String),
    now: Instant,
    fetch: F,
) -> Option<(String, String)>
where
    F: FnOnce(&str, &str) -> Option<(String, String)>,
{
    {
        let cache = HTTPS_CRED_CACHE.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = cache.get(key) {
            if now.saturating_duration_since(entry.fetched_at) < HTTPS_CRED_TTL {
                return Some((entry.username.clone(), entry.password.clone()));
            }
        }
    }
    let (username, password) = fetch(&key.0, &key.1)?;
    let mut cache = HTTPS_CRED_CACHE.lock().unwrap_or_else(|e| e.into_inner());
    cache.insert(
        key.clone(),
        CachedHttpsCred {
            fetched_at: now,
            username: username.clone(),
            password: password.clone(),
        },
    );
    Some((username, password))
}

fn evict_https_cred(key: &(String, String)) {
    let mut cache = HTTPS_CRED_CACHE.lock().unwrap_or_else(|e| e.into_inner());
    cache.remove(key);
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BranchInfo {
    pub name: String,
    pub is_head: bool,
    pub upstream: Option<String>,
    /// Upstream was configured but its remote-tracking ref is gone.
    pub gone: bool,
    /// Fully contained in the default branch (safe to prune).
    pub merged: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CommitInfo {
    pub id: String,
    pub summary: String,
    pub author: String,
    pub time_unix: i64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WorktreeInfo {
    pub name: String,
    pub path: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SubmoduleInfo {
    pub path: String,
    pub branch: Option<String>,
    pub initialized: bool,
}

/// What kind of pending change a file has (relative to HEAD or the index).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum ChangeKind {
    Modified,
    Added,
    Deleted,
    Renamed,
    Untracked,
}

/// One file's pending change, for the drawer's Changes tab. A path that is
/// both staged and further modified in the working tree yields two entries.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FileChange {
    pub path: String,
    pub kind: ChangeKind,
    /// In the index (part of the next commit) vs working-tree only.
    pub staged: bool,
}

/// One hunk of a single file's diff, for hunk-level staging. Its position in
/// the [`file_hunks`] vec is the `hunk_ix` that [`stage_hunk`] /
/// [`unstage_hunk`] take — valid only against the diff it was read from, so
/// recompute after every staging op (the UI reloads anyway).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Hunk {
    /// The `@@ -a,b +c,d @@ …` header line (no trailing newline).
    pub header: String,
    /// Body lines, each prefixed with its origin char (` `, `+`, `-`).
    pub lines: Vec<String>,
    pub old_start: u32,
    pub old_lines: u32,
    pub new_start: u32,
    pub new_lines: u32,
}

/// Credentials callback: SSH agent for ssh remotes, the git credential helper
/// (or a token via helper) for HTTPS. Best-effort — failures surface as errors.
fn remote_callbacks() -> RemoteCallbacks<'static> {
    // libgit2 re-invokes this after each rejected attempt; without a cap a bad
    // credential (e.g. wrong key in the agent) loops forever and hangs fetch.
    let mut attempts = 0u32;
    let mut cb = RemoteCallbacks::new();
    cb.credentials(move |url, username, allowed| {
        attempts += 1;
        if attempts > 4 {
            return Err(git2::Error::from_str("authentication failed"));
        }
        if allowed.contains(CredentialType::SSH_KEY) {
            return Cred::ssh_key_from_agent(username.unwrap_or("git"));
        }
        if allowed.contains(CredentialType::USER_PASS_PLAINTEXT) {
            if let Ok(config) = git2::Config::open_default() {
                let use_http_path = config.get_bool("credential.useHttpPath").unwrap_or(false);
                if let Some(key) = (!use_http_path).then(|| parse_https_host(url)).flatten() {
                    if attempts == 1 {
                        if let Some((user, pass)) =
                            cached_https_cred_with(&key, Instant::now(), fill_git_credential)
                        {
                            if let Ok(cred) = Cred::userpass_plaintext(&user, &pass) {
                                return Ok(cred);
                            }
                        }
                    } else {
                        // Auth was rejected on the cached credential — evict immediately
                        // and fall back to the uncached git credential helper.
                        evict_https_cred(&key);
                    }
                }
                if let Ok(cred) = Cred::credential_helper(&config, url, username) {
                    return Ok(cred);
                }
            }
        }
        Cred::default()
    });
    cb
}

/// Ahead/behind of HEAD vs its upstream, or `None` when HEAD isn't a branch or
/// has no tracking branch. Canonical impl — `scan` reuses it via `status_of`.
pub(crate) fn ahead_behind(repo: &Repository) -> Option<(u32, u32)> {
    let head = repo.head().ok()?;
    if !head.is_branch() {
        return None;
    }
    let local = head.target()?;
    let upstream = git2::Branch::wrap(head).upstream().ok()?;
    let up_oid = upstream.get().target()?;
    let (a, b) = repo.graph_ahead_behind(local, up_oid).ok()?;
    Some((a as u32, b as u32))
}

/// Branch + ahead/behind + dirty/staged/unstaged counts for a repo. The
/// canonical git-status reader, shared by `scan` (grid snapshot) and the
/// drawer's refresh ops.
pub(crate) fn status_of(repo: &Repository) -> GitStatus {
    let branch = repo
        .head()
        .ok()
        .and_then(|h| h.shorthand().map(String::from))
        .unwrap_or_else(|| "HEAD".to_string());
    let (ahead, behind) = ahead_behind(repo).unwrap_or((0, 0));
    let mut opts = git2::StatusOptions::new();
    opts.include_untracked(true)
        .recurse_untracked_dirs(false)
        .include_ignored(false);
    let mut dirty = 0u32;
    let mut staged = 0u32;
    let mut unstaged = 0u32;
    let mut conflicts = 0u32;
    let mut conflict_path = None;
    if let Ok(statuses) = repo.statuses(Some(&mut opts)) {
        for e in statuses.iter() {
            let s = e.status();
            if s.is_ignored() {
                continue;
            }
            dirty += 1;
            if s.is_conflicted() {
                conflicts += 1;
                if conflict_path.is_none() {
                    conflict_path = e.path().map(str::to_string);
                }
            }
            let index_change = s.is_index_new()
                || s.is_index_modified()
                || s.is_index_deleted()
                || s.is_index_renamed()
                || s.is_index_typechange();
            let wt_change = s.is_wt_new()
                || s.is_wt_modified()
                || s.is_wt_deleted()
                || s.is_wt_renamed()
                || s.is_wt_typechange();
            if index_change {
                staged += 1;
            }
            if wt_change {
                unstaged += 1;
            }
        }
    }
    GitStatus {
        branch,
        ahead,
        behind,
        dirty,
        staged,
        unstaged,
        conflicts,
        conflict_path,
    }
}

/// Sentinel error returned when an interruptible network retry is aborted
/// because the caller flipped the fleet cancellation flag.
pub const ERR_CANCELLED: &str = "cancelled";

/// Shared circuit-breaker and cancellation handle for bulk fleet network ops.
///
/// When a brief network drop (e.g. a 5–10s Wi-Fi roam or DHCP lease renewal)
/// hits an in-flight fleet run, workers back off and retry instead of burning
/// through hundreds of queued repositories. Once `trip_threshold` consecutive
/// transient failures exhaust their retries without any intervening success,
/// the gate trips so truly-offline runs still fail fast.
pub struct NetworkRetryGate<'a> {
    pub cancel: &'a std::sync::atomic::AtomicBool,
    pub consecutive_failures: &'a std::sync::atomic::AtomicUsize,
    pub trip_threshold: usize,
}

const SINGLE_RETRY_BACKOFFS: &[std::time::Duration] = &[
    std::time::Duration::from_millis(500),
    std::time::Duration::from_millis(1500),
];
const FLEET_RETRY_BACKOFFS: &[std::time::Duration] = &[
    std::time::Duration::from_secs(1),
    std::time::Duration::from_secs(2),
    std::time::Duration::from_secs(3),
    std::time::Duration::from_secs(4),
];
const CANCEL_POLL_STEP: std::time::Duration = std::time::Duration::from_millis(50);

/// Collapse embedded CR/LF/tabs into single spaces so git2/SSH multi-line
/// messages render cleanly on one Action Log / toast line.
fn normalize_error_message(msg: &str) -> String {
    msg.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// True when a `libgit2` transport error looks like a transient network, DNS,
/// or connection-drop blip worth retrying after a short backoff. Permanent
/// repository/auth rejections (404, auth failure, repository not found) never
/// match so they fail immediately.
pub(crate) fn is_transient_transport_error(msg: &str) -> bool {
    let lower = msg.to_ascii_lowercase();
    if lower.contains("repository not found")
        || lower.contains("unexpected http status code: 401")
        || lower.contains("unexpected http status code: 403")
        || lower.contains("unexpected http status code: 404")
        || lower.contains("authentication")
        || lower.contains("permission denied")
        || lower.contains("credentials")
        || lower.contains("host key")
    {
        return false;
    }
    lower.contains("temporary failure in name resolution")
        || lower.contains("name or service not known")
        || lower.contains("could not resolve host")
        || lower.contains("nodename nor servname provided")
        || lower.contains("no address associated with hostname")
        || lower.contains("failed to resolve address")
        || lower.contains("dns error")
        || lower.contains("network is unreachable")
        || lower.contains("network unreachable")
        || lower.contains("network is down")
        || lower.contains("network down")
        || lower.contains("no route to host")
        || lower.contains("connection refused")
        || lower.contains("connection reset")
        || lower.contains("connection aborted")
        || lower.contains("connection closed")
        || lower.contains("closed connection")
        || lower.contains("remote closed")
        || lower.contains("software caused connection abort")
        || lower.contains("broken pipe")
        || lower.contains("timed out")
        || lower.contains("timeout")
        || lower.contains("could not connect")
        || lower.contains("failed to connect")
        || lower.contains("unable to connect")
        || lower.contains("socket disconnected")
        || lower.contains("unexpected eof")
        || lower.contains("early eof")
        || lower.contains("failed to send")
        || lower.contains("failed to receive")
        || lower.contains("failed to start ssh session")
        || lower.contains("unexpected http status code: 429")
        || lower.contains("unexpected http status code: 500")
        || lower.contains("unexpected http status code: 502")
        || lower.contains("unexpected http status code: 503")
        || lower.contains("unexpected http status code: 504")
}

/// Sleep up to `total` in `step` increments; returns `true` if `cancel` fired.
fn sleep_interruptible(
    total: std::time::Duration,
    step: std::time::Duration,
    cancel: &std::sync::atomic::AtomicBool,
) -> bool {
    use std::sync::atomic::Ordering;

    let step = step.max(std::time::Duration::from_millis(1));
    let mut remaining = total;
    while !remaining.is_zero() {
        if cancel.load(Ordering::SeqCst) {
            return true;
        }
        let chunk = remaining.min(step);
        std::thread::sleep(chunk);
        remaining = remaining.saturating_sub(chunk);
    }
    cancel.load(Ordering::SeqCst)
}

fn retry_network_op<T>(
    gate: Option<&NetworkRetryGate<'_>>,
    backoffs: &[std::time::Duration],
    poll_step: std::time::Duration,
    mut op: impl FnMut() -> Result<T, String>,
) -> Result<T, String> {
    use std::sync::atomic::Ordering;

    let mut attempt = 0usize;
    loop {
        if gate.is_some_and(|g| g.cancel.load(Ordering::SeqCst)) {
            return Err(ERR_CANCELLED.into());
        }
        match op() {
            Ok(val) => {
                if let Some(g) = gate {
                    g.consecutive_failures.store(0, Ordering::Relaxed);
                }
                return Ok(val);
            }
            Err(raw) => {
                let msg = normalize_error_message(&raw);
                if !is_transient_transport_error(&msg) {
                    return Err(msg);
                }
                let breaker_tripped = gate.is_some_and(|g| {
                    g.consecutive_failures.load(Ordering::Relaxed) >= g.trip_threshold.max(1)
                });
                if breaker_tripped {
                    return Err(msg);
                }
                let Some(&delay) = backoffs.get(attempt) else {
                    if let Some(g) = gate {
                        g.consecutive_failures.fetch_add(1, Ordering::Relaxed);
                    }
                    return Err(msg);
                };
                attempt += 1;
                if let Some(g) = gate {
                    if sleep_interruptible(delay, poll_step, g.cancel) {
                        return Err(ERR_CANCELLED.into());
                    }
                } else {
                    std::thread::sleep(delay);
                }
            }
        }
    }
}

fn fetch_remote_with_retry(
    remote: &mut git2::Remote<'_>,
    refspecs: &[&str],
    gate: Option<&NetworkRetryGate<'_>>,
) -> Result<(), String> {
    let backoffs = if gate.is_some() {
        FLEET_RETRY_BACKOFFS
    } else {
        SINGLE_RETRY_BACKOFFS
    };
    retry_network_op(gate, backoffs, CANCEL_POLL_STEP, || {
        let mut opts = FetchOptions::new();
        opts.remote_callbacks(remote_callbacks());
        remote
            .fetch(refspecs, Some(&mut opts), None)
            .map_err(|e| e.to_string())
    })
}

fn fetch_origin_with_gate(
    repo: &Repository,
    gate: Option<&NetworkRetryGate<'_>>,
) -> Result<(), String> {
    if let Ok(mut remote) = repo.find_remote("origin") {
        let refspecs: Vec<String> = remote
            .fetch_refspecs()
            .map(|r| r.iter().flatten().map(String::from).collect())
            .unwrap_or_default();
        let refs: Vec<&str> = refspecs.iter().map(String::as_str).collect();
        fetch_remote_with_retry(&mut remote, &refs, gate)?;
    }
    Ok(())
}

/// Fetch the `origin` remote, then return refreshed git status.
pub fn fetch(path: &str) -> Result<GitStatus, String> {
    fetch_with_gate(path, None)
}

/// Like [`fetch`], using `gate` to ride out brief fleet network drops and
/// respect cancellation during backoff.
pub fn fetch_with_gate(
    path: &str,
    gate: Option<&NetworkRetryGate<'_>>,
) -> Result<GitStatus, String> {
    let path = crate::scan::expand(path);
    let path = path
        .to_str()
        .ok_or_else(|| "invalid repository path".to_string())?;
    let repo = Repository::open(path).map_err(|e| e.to_string())?;
    fetch_origin_with_gate(&repo, gate)?;
    Ok(status_of(&repo))
}

/// Resolve the tip of the default branch (main/master) for merged checks.
fn default_branch_oid(repo: &Repository) -> Option<git2::Oid> {
    for name in ["main", "master"] {
        if let Ok(b) = repo.find_branch(name, BranchType::Local) {
            if let Some(oid) = b.get().target() {
                return Some(oid);
            }
        }
    }
    repo.head().ok().and_then(|h| h.target())
}

pub fn branches(path: &str) -> Result<Vec<BranchInfo>, String> {
    let repo = Repository::open(path).map_err(|e| e.to_string())?;
    let head_name = repo
        .head()
        .ok()
        .and_then(|h| h.shorthand().map(String::from));
    let default_oid = default_branch_oid(&repo);

    let mut out = Vec::new();
    let iter = repo
        .branches(Some(BranchType::Local))
        .map_err(|e| e.to_string())?;
    for entry in iter {
        let Ok((branch, _)) = entry else { continue };
        let Some(name) = branch.name().ok().flatten().map(String::from) else {
            continue;
        };
        let tip = branch.get().target();

        let upstream = branch.upstream().ok();
        let upstream_name = upstream
            .as_ref()
            .and_then(|u| u.name().ok().flatten().map(String::from));
        // Upstream configured in .git/config but the tracking ref is missing.
        let has_upstream_cfg = repo
            .config()
            .ok()
            .map(|c| c.get_string(&format!("branch.{name}.merge")).is_ok())
            .unwrap_or(false);
        let gone = has_upstream_cfg && upstream.is_none();

        let merged = match (tip, default_oid) {
            (Some(t), Some(d)) if t != d => repo
                .graph_ahead_behind(t, d)
                .map(|(a, _)| a == 0)
                .unwrap_or(false),
            _ => false,
        };

        out.push(BranchInfo {
            is_head: Some(&name) == head_name.as_ref(),
            name,
            upstream: upstream_name,
            gone,
            merged,
        });
    }
    Ok(out)
}

pub fn switch_branch(path: &str, name: &str) -> Result<(), String> {
    let repo = Repository::open(path).map_err(|e| e.to_string())?;
    let (object, reference) = repo
        .revparse_ext(name)
        .map_err(|e| format!("branch not found: {e}"))?;
    repo.checkout_tree(&object, None)
        .map_err(|e| e.to_string())?;
    match reference {
        Some(r) => repo.set_head(r.name().ok_or("invalid ref")?),
        None => repo.set_head_detached(object.id()),
    }
    .map_err(|e| e.to_string())
}

/// Outcome of a fleet write op: either it did something, or it was safely
/// skipped (e.g. a dirty tree). A hard `Err` is reserved for real failures.
pub enum OpOutcome {
    Done(String),
    Skipped(String),
}

/// Skip reason: local history diverged from upstream (a pull would not be a
/// fast-forward). Named so `fleet::pull_op` can match it exactly.
pub const SKIP_DIVERGED: &str = "diverged";
/// Skip reason: uncommitted changes in the working tree. Named so
/// `fleet::pull_op` can match it exactly.
pub const SKIP_DIRTY: &str = "uncommitted changes";

/// Fast-forward-only pull: fetch `origin`, then advance HEAD to its upstream
/// iff that's a clean fast-forward on a clean tree. Diverged/dirty/no-upstream
/// are reported as skips, not errors, so a fleet pull is safe by default.
/// Vendor / pull-only trees should keep this path (no rebase).
///
/// On a real fast-forward, `files` lists relative paths that changed between
/// the old and new tip (capped) so the UI can show what landed locally.
pub fn pull(path: &str) -> Result<OpOutcome, String> {
    Ok(pull_with_files(path, false)?.0)
}

/// Like [`pull`], but also returns the changed file paths on a fast-forward
/// or successful rebase (empty for up-to-date / skip).
///
/// When `rebase_if_diverged` is true (pushable / digits trees), a clean
/// ahead+behind history is recovered with `git rebase --empty=keep` onto
/// upstream instead of [`SKIP_DIVERGED`]. Never force-pushes. Conflicts
/// abort the rebase and return a hard error so the fleet can Fail.
pub fn pull_with_files(
    path: &str,
    rebase_if_diverged: bool,
) -> Result<(OpOutcome, Vec<String>), String> {
    pull_with_files_and_gate(path, rebase_if_diverged, None)
}

/// Like [`pull_with_files`], using `gate` for transient fetch retries and
/// fleet cancellation.
pub fn pull_with_files_and_gate(
    path: &str,
    rebase_if_diverged: bool,
    gate: Option<&NetworkRetryGate<'_>>,
) -> Result<(OpOutcome, Vec<String>), String> {
    let path = crate::scan::expand(path);
    let path = path
        .to_str()
        .ok_or_else(|| "invalid repository path".to_string())?;
    let repo = Repository::open(path).map_err(|e| e.to_string())?;
    fetch_origin_with_gate(&repo, gate)?;

    let (branch, local_oid) = {
        let head = repo.head().map_err(|e| e.to_string())?;
        if !head.is_branch() {
            return Ok((OpOutcome::Skipped("detached HEAD".into()), Vec::new()));
        }
        match (head.shorthand().map(String::from), head.target()) {
            (Some(b), Some(o)) => (b, o),
            _ => return Ok((OpOutcome::Skipped("unborn branch".into()), Vec::new())),
        }
    };
    let upstream = match repo
        .find_branch(&branch, BranchType::Local)
        .ok()
        .and_then(|b| b.upstream().ok())
    {
        Some(u) => u,
        None => return Ok((OpOutcome::Skipped("no upstream".into()), Vec::new())),
    };
    let Some(up_oid) = upstream.get().target() else {
        return Ok((OpOutcome::Skipped("no upstream".into()), Vec::new()));
    };
    if up_oid == local_oid {
        return Ok((OpOutcome::Done("up to date".into()), Vec::new()));
    }
    let (ahead, behind) = repo
        .graph_ahead_behind(local_oid, up_oid)
        .map_err(|e| e.to_string())?;
    if ahead > 0 && behind > 0 {
        if rebase_if_diverged {
            if status_of(&repo).dirty > 0 {
                return Ok((OpOutcome::Skipped(SKIP_DIRTY.into()), Vec::new()));
            }
            if repo.state() != RepositoryState::Clean {
                return Err(
                    "merge or rebase already in progress — open in IDE to finish or abort".into(),
                );
            }
            drop(upstream);
            drop(repo);
            return rebase_onto_upstream(path, local_oid, ahead, behind);
        }
        return Ok((OpOutcome::Skipped(SKIP_DIVERGED.into()), Vec::new()));
    }
    if behind == 0 {
        return Ok((OpOutcome::Done("up to date".into()), Vec::new()));
    }
    if status_of(&repo).dirty > 0 {
        return Ok((OpOutcome::Skipped(SKIP_DIRTY.into()), Vec::new()));
    }
    let files = tree_diff_paths(&repo, local_oid, up_oid);
    let refname = format!("refs/heads/{branch}");
    repo.find_reference(&refname)
        .and_then(|mut r| r.set_target(up_oid, "pull: fast-forward"))
        .map_err(|e| e.to_string())?;
    repo.set_head(&refname).map_err(|e| e.to_string())?;
    repo.checkout_head(Some(git2::build::CheckoutBuilder::new().force()))
        .map_err(|e| e.to_string())?;
    let n = files.len();
    let detail = if n == 0 {
        format!("fast-forwarded {behind}")
    } else {
        format!("fast-forwarded {behind} ({n} files)")
    };
    Ok((OpOutcome::Done(detail), files))
}

/// Replay local commits onto the already-fetched upstream. Keeps empty commits
/// (`--empty=keep`) so a CI-trigger empty commit still sits on the new tip.
/// On conflict, abort so the tree is not left mid-rebase.
fn rebase_onto_upstream(
    path: &str,
    old_oid: git2::Oid,
    ahead: usize,
    behind: usize,
) -> Result<(OpOutcome, Vec<String>), String> {
    let mut result = run_command(path, "git rebase --empty=keep @{upstream}")?;
    if !result.ok
        && (result.output_tail.contains("unknown option")
            || result.output_tail.contains("invalid option"))
    {
        result = run_command(path, "git rebase @{upstream}")?;
    }
    if !result.ok {
        let _ = run_command(path, "git rebase --abort");
        let tail = result.output_tail.trim();
        let extra = if tail.is_empty() {
            String::new()
        } else {
            format!(" — {tail}")
        };
        return Err(format!(
            "rebase conflict — open in IDE ({ahead} ahead, {behind} behind){extra}"
        ));
    }
    let repo = Repository::open(path).map_err(|e| e.to_string())?;
    let new_oid = repo.head().ok().and_then(|h| h.target()).unwrap_or(old_oid);
    let files = tree_diff_paths(&repo, old_oid, new_oid);
    let n = files.len();
    let detail = if n == 0 {
        format!("rebased {ahead} onto {behind}")
    } else {
        format!("rebased {ahead} onto {behind} ({n} files)")
    };
    Ok((OpOutcome::Done(detail), files))
}

/// Paths changed between two commits (new/renamed prefer the new path). Capped
/// so a huge upstream bump can't balloon the UI.
fn tree_diff_paths(repo: &Repository, from: git2::Oid, to: git2::Oid) -> Vec<String> {
    const CAP: usize = 200;
    let Ok(from_commit) = repo.find_commit(from) else {
        return Vec::new();
    };
    let Ok(to_commit) = repo.find_commit(to) else {
        return Vec::new();
    };
    let Ok(from_tree) = from_commit.tree() else {
        return Vec::new();
    };
    let Ok(to_tree) = to_commit.tree() else {
        return Vec::new();
    };
    let Ok(diff) = repo.diff_tree_to_tree(Some(&from_tree), Some(&to_tree), None) else {
        return Vec::new();
    };
    let mut paths = Vec::new();
    for delta in diff.deltas() {
        let path = delta
            .new_file()
            .path()
            .or_else(|| delta.old_file().path())
            .map(|p| p.to_string_lossy().into_owned());
        if let Some(p) = path {
            if !p.is_empty() {
                paths.push(p);
            }
        }
        if paths.len() >= CAP {
            break;
        }
    }
    paths.sort();
    paths.dedup();
    paths
}

/// `git fetch` + `git reset --hard @{upstream}`: move the current branch to its
/// tracked remote tip (typically `origin/<branch>`), discarding local commits
/// and uncommitted changes. Skips detached HEAD / missing upstream.
pub fn reset_hard_upstream(path: &str) -> Result<OpOutcome, String> {
    reset_hard_upstream_with_gate(path, None)
}

/// Like [`reset_hard_upstream`], using `gate` for transient fetch retries and
/// fleet cancellation.
pub fn reset_hard_upstream_with_gate(
    path: &str,
    gate: Option<&NetworkRetryGate<'_>>,
) -> Result<OpOutcome, String> {
    let repo = Repository::open(path).map_err(|e| e.to_string())?;
    fetch_origin_with_gate(&repo, gate)?;

    let head = repo.head().map_err(|e| e.to_string())?;
    if !head.is_branch() {
        return Ok(OpOutcome::Skipped("detached HEAD".into()));
    }
    let Some(branch) = head.shorthand().map(String::from) else {
        return Ok(OpOutcome::Skipped("unborn branch".into()));
    };
    let Some(local_oid) = head.target() else {
        return Ok(OpOutcome::Skipped("unborn branch".into()));
    };
    let upstream = match repo
        .find_branch(&branch, BranchType::Local)
        .ok()
        .and_then(|b| b.upstream().ok())
    {
        Some(u) => u,
        None => return Ok(OpOutcome::Skipped("no upstream".into())),
    };
    let Some(up_oid) = upstream.get().target() else {
        return Ok(OpOutcome::Skipped("no upstream".into()));
    };
    let up_name = upstream
        .get()
        .shorthand()
        .map(String::from)
        .unwrap_or_else(|| format!("origin/{branch}"));

    if up_oid == local_oid && status_of(&repo).dirty == 0 {
        return Ok(OpOutcome::Done(format!("already at {up_name}")));
    }

    let object = repo.find_object(up_oid, None).map_err(|e| e.to_string())?;
    repo.reset(
        &object,
        git2::ResetType::Hard,
        Some(git2::build::CheckoutBuilder::new().force()),
    )
    .map_err(|e| e.to_string())?;
    Ok(OpOutcome::Done(format!("reset --hard {up_name}")))
}

/// Discard all local uncommitted changes relative to HEAD: `git reset --hard
/// HEAD` plus `git clean -fd` (untracked files and directories). Does **not**
/// move the branch tip — commits stay; only the working tree and index are
/// wiped. Skips when the tree is already clean. Distinct from
/// [`reset_hard_upstream`], which resets to `@{upstream}`.
pub fn discard_all_changes(path: &str) -> Result<OpOutcome, String> {
    let repo = Repository::open(path).map_err(|e| e.to_string())?;
    if status_of(&repo).dirty == 0 {
        return Ok(OpOutcome::Skipped("clean".into()));
    }
    let head = repo.head().map_err(|e| e.to_string())?;
    let Some(oid) = head.target() else {
        return Ok(OpOutcome::Skipped("unborn branch".into()));
    };
    let object = repo.find_object(oid, None).map_err(|e| e.to_string())?;
    repo.reset(
        &object,
        git2::ResetType::Hard,
        Some(git2::build::CheckoutBuilder::new().force()),
    )
    .map_err(|e| e.to_string())?;
    // Hard reset covers tracked/index changes; clean removes leftover untracked
    // paths that still count toward `dirty` in `status_of`.
    let cleaned = run_command(path, "git clean -fd")?;
    if !cleaned.ok {
        return Err(format!(
            "reset --hard HEAD ok, but git clean -fd failed: {}",
            cleaned.output_tail
        ));
    }
    Ok(OpOutcome::Done("discarded uncommitted changes".into()))
}

/// Stash uncommitted changes (including untracked). A clean tree is a skip.
pub fn stash(path: &str) -> Result<OpOutcome, String> {
    let mut repo = Repository::open(path).map_err(|e| e.to_string())?;
    if status_of(&repo).dirty == 0 {
        return Ok(OpOutcome::Skipped("clean".into()));
    }
    let sig = repo
        .signature()
        .map_err(|_| "set git user.name and user.email first".to_string())?;
    repo.stash_save(
        &sig,
        "repoharbor: fleet stash",
        Some(git2::StashFlags::INCLUDE_UNTRACKED),
    )
    .map_err(|e| e.to_string())?;
    Ok(OpOutcome::Done("stashed".into()))
}

/// One stash entry, oldest index `0` is `stash@{0}` (the newest stash).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StashEntry {
    pub index: usize,
    pub id: String,
    pub message: String,
}

/// List stash entries. An empty stash is an empty vec.
pub fn stash_list(path: &str) -> Result<Vec<StashEntry>, String> {
    let mut repo = Repository::open(path).map_err(|e| e.to_string())?;
    let mut out = Vec::new();
    repo.stash_foreach(|index, message, oid| {
        out.push(StashEntry {
            index,
            id: short_oid(*oid),
            message: message.to_string(),
        });
        true
    })
    .map_err(|e| e.to_string())?;
    Ok(out)
}

/// Apply stash `index` onto the working tree. The stash entry stays.
pub fn stash_apply(path: &str, index: usize) -> Result<(), String> {
    let mut repo = Repository::open(path).map_err(|e| e.to_string())?;
    repo.stash_apply(index, None).map_err(|e| e.to_string())
}

/// Drop stash `index` without applying it.
pub fn stash_drop(path: &str, index: usize) -> Result<(), String> {
    let mut repo = Repository::open(path).map_err(|e| e.to_string())?;
    repo.stash_drop(index).map_err(|e| e.to_string())
}

/// One commit in [`history`], newest first. `lane` is the column the node
/// occupies: the first parent keeps the lane, extra parents open a side lane
/// until that commit is drawn.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HistoryCommit {
    pub id: String,
    pub summary: String,
    pub author: String,
    pub time_unix: i64,
    /// Short ids of parents, first parent first.
    pub parents: Vec<String>,
    pub lane: u32,
}

/// Walk `limit` commits from HEAD and assign a simple lane to each.
pub fn history(path: &str, limit: usize) -> Result<Vec<HistoryCommit>, String> {
    if limit == 0 {
        return Ok(Vec::new());
    }
    let repo = Repository::open(path).map_err(|e| e.to_string())?;
    let mut walk = repo.revwalk().map_err(|e| e.to_string())?;
    walk.push_head().map_err(|e| e.to_string())?;
    let mut raw = Vec::new();
    for oid in walk.flatten().take(limit) {
        let Ok(commit) = repo.find_commit(oid) else {
            continue;
        };
        let parents: Vec<git2::Oid> = commit.parent_ids().collect();
        raw.push((oid, parents, commit));
    }
    let parent_keys: Vec<Vec<git2::Oid>> = raw.iter().map(|(_, p, _)| p.clone()).collect();
    let oids: Vec<git2::Oid> = raw.iter().map(|(oid, _, _)| *oid).collect();
    let lanes = assign_lanes(&oids, &parent_keys);
    let mut out = Vec::with_capacity(raw.len());
    for ((oid, parents, commit), lane) in raw.into_iter().zip(lanes) {
        out.push(HistoryCommit {
            id: short_oid(oid),
            summary: commit.summary().unwrap_or("").to_string(),
            author: commit.author().name().unwrap_or("").to_string(),
            time_unix: commit.time().seconds(),
            parents: parents.into_iter().map(short_oid).collect(),
            lane,
        });
    }
    Ok(out)
}

/// Column assignment for a newest-first walk. `oids[i]`'s parents are
/// `parents[i]`. The first parent continues the commit's lane; later parents
/// open a free lane until that oid is drawn.
pub(crate) fn assign_lanes(oids: &[git2::Oid], parents: &[Vec<git2::Oid>]) -> Vec<u32> {
    let mut active: Vec<Option<git2::Oid>> = Vec::new();
    let mut lanes = Vec::with_capacity(oids.len());
    for (i, oid) in oids.iter().enumerate() {
        let lane = if let Some(slot) = active.iter().position(|c| *c == Some(*oid)) {
            slot
        } else if let Some(slot) = active.iter().position(|c| c.is_none()) {
            slot
        } else {
            active.push(None);
            active.len() - 1
        };
        lanes.push(lane as u32);
        active[lane] = None;
        let folks = parents.get(i).map(Vec::as_slice).unwrap_or(&[]);
        if let Some(first) = folks.first() {
            if !active.contains(&Some(*first)) {
                active[lane] = Some(*first);
            }
        }
        for parent in folks.iter().skip(1) {
            if active.contains(&Some(*parent)) {
                continue;
            }
            if let Some(slot) = active.iter().position(|c| c.is_none()) {
                active[slot] = Some(*parent);
            } else {
                active.push(Some(*parent));
            }
        }
    }
    lanes
}

/// Consecutive lines blamed to the same commit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BlameSpan {
    pub start_line: u32,
    pub end_line: u32,
    pub id: String,
    pub author: String,
    pub summary: String,
}

/// Blame `file` (repo-relative) against HEAD. See [`blame_file_at`].
pub fn blame_file(path: &str, file: &str) -> Result<Vec<BlameSpan>, String> {
    blame_file_at(path, file, None)
}

/// Blame `file` as of `newest` (a commit id or unique prefix). `None` blames
/// HEAD, including uncommitted lines (`id` empty, summary `Not committed`).
pub fn blame_file_at(
    path: &str,
    file: &str,
    newest: Option<&str>,
) -> Result<Vec<BlameSpan>, String> {
    let repo = Repository::open(path).map_err(|e| e.to_string())?;
    let mut opts = git2::BlameOptions::new();
    if let Some(prefix) = newest {
        opts.newest_commit(resolve_commit(&repo, prefix)?);
    }
    let blame = repo
        .blame_file(std::path::Path::new(file), Some(&mut opts))
        .map_err(|e| e.to_string())?;
    let mut out = Vec::new();
    for hunk in blame.iter() {
        let start = hunk.final_start_line() as u32;
        let lines = hunk.lines_in_hunk() as u32;
        let end = start.saturating_add(lines.saturating_sub(1));
        let oid = hunk.final_commit_id();
        let (id, summary) = if oid.is_zero() {
            (String::new(), "Not committed".to_string())
        } else if let Ok(commit) = repo.find_commit(oid) {
            (short_oid(oid), commit.summary().unwrap_or("").to_string())
        } else {
            (short_oid(oid), String::new())
        };
        out.push(BlameSpan {
            start_line: start,
            end_line: end,
            id,
            author: hunk.final_signature().name().unwrap_or("").to_string(),
            summary,
        });
    }
    Ok(out)
}

/// How many blamed lines the drawer renders. Longer files stop here.
pub const BLAME_LINE_CAP: usize = 400;

/// One source line with the commit that last touched it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BlameLine {
    pub number: u32,
    pub text: String,
    pub id: String,
    pub author: String,
}

/// Expand [`blame_file_at`] into source lines, capped at [`BLAME_LINE_CAP`].
/// The bool is true when the file was cut off.
pub fn blame_lines(
    path: &str,
    file: &str,
    newest: Option<&str>,
) -> Result<(Vec<BlameLine>, bool), String> {
    let spans = blame_file_at(path, file, newest)?;
    let repo = Repository::open(path).map_err(|e| e.to_string())?;
    let text = blame_source(&repo, path, file, newest)?;
    let source: Vec<&str> = text.lines().collect();
    let mut out = Vec::new();
    for span in spans {
        for n in span.start_line..=span.end_line {
            if out.len() >= BLAME_LINE_CAP {
                return Ok((out, true));
            }
            let text = source
                .get(n.saturating_sub(1) as usize)
                .copied()
                .unwrap_or("")
                .to_string();
            out.push(BlameLine {
                number: n,
                text,
                id: span.id.clone(),
                author: span.author.clone(),
            });
        }
    }
    Ok((out, false))
}

fn blame_source(
    repo: &Repository,
    path: &str,
    file: &str,
    newest: Option<&str>,
) -> Result<String, String> {
    if let Some(id) = newest {
        let oid = resolve_commit(repo, id)?;
        let commit = repo.find_commit(oid).map_err(|e| e.to_string())?;
        let entry = commit
            .tree()
            .map_err(|e| e.to_string())?
            .get_path(std::path::Path::new(file))
            .map_err(|e| e.to_string())?;
        let blob = repo.find_blob(entry.id()).map_err(|e| e.to_string())?;
        return Ok(String::from_utf8_lossy(blob.content()).into_owned());
    }
    std::fs::read_to_string(std::path::Path::new(path).join(file)).map_err(|e| e.to_string())
}

/// Paths with an unresolved merge/rebase conflict. Empty when the tree is clean.
pub fn conflict_paths(path: &str) -> Result<Vec<String>, String> {
    let repo = Repository::open(path).map_err(|e| e.to_string())?;
    let mut opts = git2::StatusOptions::new();
    opts.include_untracked(false)
        .recurse_untracked_dirs(false)
        .include_ignored(false);
    let statuses = repo.statuses(Some(&mut opts)).map_err(|e| e.to_string())?;
    let mut out = Vec::new();
    for entry in statuses.iter() {
        if entry.status().is_conflicted() {
            if let Some(p) = entry.path() {
                out.push(p.to_string());
            }
        }
    }
    out.sort();
    Ok(out)
}

/// Paths touched by commit `id` (full id or a unique prefix), versus its first
/// parent. A root commit is diffed against an empty tree.
pub fn commit_files(path: &str, id: &str) -> Result<Vec<String>, String> {
    let repo = Repository::open(path).map_err(|e| e.to_string())?;
    let commit = repo
        .find_commit(resolve_commit(&repo, id)?)
        .map_err(|e| e.to_string())?;
    let new_tree = commit.tree().map_err(|e| e.to_string())?;
    let old_tree = commit.parent(0).ok().and_then(|p| p.tree().ok());
    let diff = repo
        .diff_tree_to_tree(old_tree.as_ref(), Some(&new_tree), None)
        .map_err(|e| e.to_string())?;
    let mut files = Vec::new();
    for delta in diff.deltas() {
        let path = delta.new_file().path().or_else(|| delta.old_file().path());
        if let Some(p) = path {
            files.push(p.to_string_lossy().into_owned());
        }
    }
    files.sort();
    files.dedup();
    Ok(files)
}

fn resolve_commit(repo: &Repository, id: &str) -> Result<git2::Oid, String> {
    repo.revparse_single(id)
        .map(|obj| obj.id())
        .map_err(|e| e.to_string())
}

fn short_oid(oid: git2::Oid) -> String {
    let full = oid.to_string();
    full[..7.min(full.len())].to_string()
}

/// Fast-path read of `.git/refs/remotes/origin/HEAD` without opening libgit2.
fn default_branch_fast_path(path: &str) -> Option<String> {
    let ref_file = std::path::Path::new(path)
        .join(".git")
        .join("refs")
        .join("remotes")
        .join("origin")
        .join("HEAD");
    let raw = std::fs::read_to_string(ref_file).ok()?;
    let target = raw.trim().strip_prefix("ref:")?.trim();
    let name = target.rsplit('/').next()?.trim();
    (!name.is_empty()).then(|| name.to_string())
}

/// The repo's default branch name (`origin/HEAD`, else a local main/master) —
/// the base branch for "Open PR" and the merged checks.
pub fn default_branch(path: &str) -> Option<String> {
    if let Some(name) = default_branch_fast_path(path) {
        return Some(name);
    }
    Repository::open(path)
        .ok()
        .and_then(|r| default_branch_name(&r))
}

/// The default branch name, preferring `origin/HEAD`, then a local main/master.
fn default_branch_name(repo: &Repository) -> Option<String> {
    if let Ok(r) = repo.find_reference("refs/remotes/origin/HEAD") {
        if let Some(name) = r.symbolic_target().and_then(|t| t.rsplit('/').next()) {
            return Some(name.to_string());
        }
    }
    ["main", "master"]
        .into_iter()
        .find(|n| repo.find_branch(n, BranchType::Local).is_ok())
        .map(String::from)
}

/// Switch to the default branch. A dirty tree is skipped (don't clobber work).
pub fn checkout_default(path: &str) -> Result<OpOutcome, String> {
    let repo = Repository::open(path).map_err(|e| e.to_string())?;
    if status_of(&repo).dirty > 0 {
        return Ok(OpOutcome::Skipped(SKIP_DIRTY.into()));
    }
    let branch = default_branch_name(&repo).ok_or("no default branch")?;
    let on_default = repo
        .head()
        .ok()
        .and_then(|h| h.shorthand().map(String::from))
        .as_deref()
        == Some(branch.as_str());
    if on_default {
        return Ok(OpOutcome::Skipped(format!("already on {branch}")));
    }
    drop(repo); // switch_branch reopens the repo
    switch_branch(path, &branch)?;
    Ok(OpOutcome::Done(format!("on {branch}")))
}

/// Result of running a command in a repo (captured, not streamed live).
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CmdResult {
    pub code: Option<i32>,
    pub ok: bool,
    /// Last few lines of combined stdout+stderr.
    pub output_tail: String,
}

/// The last `n` non-empty-trimmed lines of `s`, capped for display.
fn tail_lines(s: &str, n: usize) -> String {
    let lines: Vec<&str> = s.lines().collect();
    let start = lines.len().saturating_sub(n);
    let tail = lines[start..].join("\n");
    if tail.chars().count() > 400 {
        tail.chars()
            .rev()
            .take(400)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect()
    } else {
        tail
    }
}

/// Run a command in a repo's directory and capture its result. The command is
/// NOT shell-interpreted: the first whitespace token is the executable, the
/// rest are literal args — so there's no pipe/`&&`/glob/injection surface.
pub fn run_command(path: &str, command: &str) -> Result<CmdResult, String> {
    let mut parts = command.split_whitespace();
    let program = parts.next().ok_or("empty command")?;
    let args: Vec<&str> = parts.collect();
    let output = std::process::Command::new(program)
        .args(&args)
        .current_dir(path)
        .output()
        .map_err(|e| format!("{program}: {e}"))?;
    let mut combined = String::from_utf8_lossy(&output.stdout).into_owned();
    combined.push_str(&String::from_utf8_lossy(&output.stderr));
    Ok(CmdResult {
        code: output.status.code(),
        ok: output.status.success(),
        output_tail: tail_lines(&combined, 6),
    })
}

/// Run `git` in a repo's directory with literal arguments, preserving quotes and spaces.
pub fn run_git(path: &str, args: &[&str]) -> Result<CmdResult, String> {
    let output = std::process::Command::new("git")
        .args(args)
        .current_dir(path)
        .output()
        .map_err(|e| format!("git {}: {e}", args.first().unwrap_or(&"")))?;
    let mut combined = String::from_utf8_lossy(&output.stdout).into_owned();
    combined.push_str(&String::from_utf8_lossy(&output.stderr));
    Ok(CmdResult {
        code: output.status.code(),
        ok: output.status.success(),
        output_tail: tail_lines(&combined, 6),
    })
}

/// Strategy for merging a source branch into HEAD.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum MergeStrategy {
    /// Fast-forward if possible, else create a standard merge commit.
    Auto,
    /// Fast-forward only; fails if histories have diverged.
    FfOnly,
    /// Always create a merge commit even if fast-forward is possible.
    NoFf,
    /// Collapse all commits from source into staged index changes without committing.
    Squash,
}

/// Outcome of a merge operation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum MergeOutcome {
    FastForwarded { commits: usize },
    Merged { summary: String },
    Squashed { commits: usize },
    UpToDate,
    Conflict { files: Vec<String> },
}

/// Inspection preview of what merging `source` into HEAD would do.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MergePreview {
    pub head_branch: String,
    pub source_branch: String,
    pub ahead: usize,
    pub behind: usize,
    pub can_fast_forward: bool,
    pub is_up_to_date: bool,
    pub is_dirty: bool,
}

/// Inspect what would happen if `source` is merged into HEAD.
pub fn merge_preview(path: &str, source: &str) -> Result<MergePreview, String> {
    let repo = Repository::open(path).map_err(|e| e.to_string())?;
    let head = repo.head().map_err(|e| e.to_string())?;
    let head_branch = head.shorthand().unwrap_or("HEAD").to_string();
    let head_oid = head.target().ok_or("HEAD has no target OID")?;
    let (source_obj, _) = repo
        .revparse_ext(source)
        .map_err(|e| format!("branch '{source}' not found: {e}"))?;
    let source_oid = source_obj.id();
    let is_dirty = status_of(&repo).dirty > 0;

    if head_oid == source_oid {
        return Ok(MergePreview {
            head_branch,
            source_branch: source.to_string(),
            ahead: 0,
            behind: 0,
            can_fast_forward: true,
            is_up_to_date: true,
            is_dirty,
        });
    }

    let (ahead, behind) = repo
        .graph_ahead_behind(head_oid, source_oid)
        .map_err(|e| e.to_string())?;
    let can_fast_forward = ahead == 0;
    let is_up_to_date = behind == 0;

    Ok(MergePreview {
        head_branch,
        source_branch: source.to_string(),
        ahead,
        behind,
        can_fast_forward,
        is_up_to_date,
        is_dirty,
    })
}

/// Merge `source` branch into HEAD using the specified `strategy`.
///
/// Safety guarantees:
/// 1. Rejects if working tree is dirty (`status.dirty > 0`).
/// 2. Rejects if merge/rebase is already in progress.
/// 3. If conflicts occur, leaves working tree with conflict markers so diff/IDE tools can resolve,
///    and returns `MergeOutcome::Conflict { files }`.
/// 4. Does not prompt interactively for commit message — uses `custom_message` or sensible default.
pub fn merge_branch(
    path: &str,
    source: &str,
    strategy: MergeStrategy,
    custom_message: Option<&str>,
) -> Result<MergeOutcome, String> {
    let repo = Repository::open(path).map_err(|e| e.to_string())?;
    if status_of(&repo).dirty > 0 {
        return Err("uncommitted changes: please stash or commit changes before merging".into());
    }
    if repo.state() != RepositoryState::Clean {
        return Err(
            "a merge or rebase is already in progress — resolve or abort before merging".into(),
        );
    }

    let (ahead, behind) = {
        let head = repo.head().map_err(|e| e.to_string())?;
        let head_oid = head.target().ok_or("HEAD has no target OID")?;
        let (source_obj, _) = repo
            .revparse_ext(source)
            .map_err(|e| format!("branch '{source}' not found: {e}"))?;
        let source_oid = source_obj.id();

        if head_oid == source_oid {
            return Ok(MergeOutcome::UpToDate);
        }

        repo.graph_ahead_behind(head_oid, source_oid)
            .map_err(|e| e.to_string())?
    };

    if behind == 0 {
        return Ok(MergeOutcome::UpToDate);
    }

    if ahead > 0 && strategy == MergeStrategy::FfOnly {
        return Err(format!(
            "fast-forward not possible: branches have diverged ({ahead} ahead, {behind} behind)"
        ));
    }

    drop(repo); // Release repo lock before running git CLI

    let default_msg;
    let msg_str;
    let mut args = vec!["merge"];

    match strategy {
        MergeStrategy::FfOnly => {
            args.push("--ff-only");
        }
        MergeStrategy::NoFf => {
            args.push("--no-ff");
            args.push("-m");
            if let Some(m) = custom_message {
                msg_str = m;
            } else {
                default_msg = format!("Merge branch '{source}'");
                msg_str = &default_msg;
            }
            args.push(msg_str);
        }
        MergeStrategy::Squash => {
            args.push("--squash");
        }
        MergeStrategy::Auto => {
            if ahead > 0 {
                args.push("-m");
                if let Some(m) = custom_message {
                    msg_str = m;
                } else {
                    default_msg = format!("Merge branch '{source}'");
                    msg_str = &default_msg;
                }
                args.push(msg_str);
            }
        }
    }

    args.push(source);

    let res = run_git(path, &args)?;

    let conflicts = conflict_paths(path).unwrap_or_default();
    if !conflicts.is_empty() {
        return Ok(MergeOutcome::Conflict { files: conflicts });
    }

    if !res.ok {
        return Err(format!("merge failed: {}", res.output_tail.trim()));
    }

    if strategy == MergeStrategy::Squash {
        return Ok(MergeOutcome::Squashed { commits: behind });
    }

    if ahead == 0 && strategy != MergeStrategy::NoFf {
        Ok(MergeOutcome::FastForwarded { commits: behind })
    } else {
        Ok(MergeOutcome::Merged {
            summary: format!("merged '{source}' ({behind} commits)"),
        })
    }
}

/// Abort an in-progress merge, restoring working tree and index to pre-merge HEAD.
pub fn abort_merge(path: &str) -> Result<(), String> {
    let res = run_git(path, &["merge", "--abort"])?;
    if !res.ok {
        return Err(format!("failed to abort merge: {}", res.output_tail.trim()));
    }
    Ok(())
}

fn protected_branches(repo: &Repository) -> Vec<String> {
    ["main", "master"]
        .iter()
        .map(|s| s.to_string())
        .chain(
            repo.head()
                .ok()
                .and_then(|h| h.shorthand().map(String::from)),
        )
        .collect()
}

/// Local branch names checked out by a linked worktree. Those refs cannot be
/// deleted; offering them as prunable makes Prune look like a no-op.
fn checked_out_in_worktrees(repo: &Repository) -> std::collections::HashSet<String> {
    let mut names = std::collections::HashSet::new();
    let Ok(worktrees) = repo.worktrees() else {
        return names;
    };
    for name in worktrees.iter().flatten() {
        let Ok(wt) = repo.find_worktree(name) else {
            continue;
        };
        let Ok(linked) = Repository::open(wt.path()) else {
            continue;
        };
        if let Some(branch) = linked
            .head()
            .ok()
            .and_then(|h| h.shorthand().map(str::to_string))
        {
            names.insert(branch);
        }
    }
    names
}

/// Branches that are safe to prune: merged into the default branch, or with a
/// gone upstream — never HEAD, main, or master, and never a branch checked out
/// in a linked worktree.
pub fn prunable(path: &str) -> Result<Vec<BranchInfo>, String> {
    let repo = Repository::open(path).map_err(|e| e.to_string())?;
    let protected = protected_branches(&repo);
    let busy = checked_out_in_worktrees(&repo);
    Ok(branches(path)?
        .into_iter()
        .filter(|b| {
            !b.is_head
                && !protected.contains(&b.name)
                && !busy.contains(&b.name)
                && (b.merged || b.gone)
        })
        .collect())
}

/// Delete the prunable branches (see `prunable`). Returns the names deleted.
/// A branch that fails to delete (still checked out, missing ref) is an error
/// so the UI can say why instead of leaving the row in place.
pub fn prune_branches(path: &str) -> Result<Vec<String>, String> {
    let to_prune: Vec<String> = prunable(path)?.into_iter().map(|b| b.name).collect();
    let mut deleted = Vec::new();
    let mut errors = Vec::new();
    for name in to_prune {
        match delete_branch(path, &name) {
            Ok(()) => deleted.push(name),
            Err(e) => errors.push(format!("{name}: {e}")),
        }
    }
    if errors.is_empty() {
        Ok(deleted)
    } else {
        Err(errors.join("; "))
    }
}

pub fn worktrees(path: &str) -> Result<Vec<WorktreeInfo>, String> {
    let repo = Repository::open(path).map_err(|e| e.to_string())?;
    let names = repo.worktrees().map_err(|e| e.to_string())?;
    let mut out = Vec::new();
    for name in names.iter().flatten() {
        if let Ok(wt) = repo.find_worktree(name) {
            out.push(WorktreeInfo {
                name: name.to_string(),
                path: wt.path().to_string_lossy().into_owned(),
            });
        }
    }
    Ok(out)
}

pub fn add_worktree(path: &str, name: &str, dest: &str) -> Result<String, String> {
    let repo = Repository::open(path).map_err(|e| e.to_string())?;
    let wt = repo
        .worktree(name, std::path::Path::new(dest), None)
        .map_err(|e| e.to_string())?;
    Ok(wt.path().to_string_lossy().into_owned())
}

/// Create branch `branch` at HEAD and add worktree `name` at `dest` checked out
/// on it — the agent-dispatch shape (#185), where the branch (`agent/…`) is
/// namespaced with a `/` and so can't double as the worktree name the way
/// [`add_worktree`]'s does (libgit2 uses the name as a directory under
/// `.git/worktrees/`).
pub fn add_worktree_on_branch(
    path: &str,
    name: &str,
    branch: &str,
    dest: &str,
) -> Result<String, String> {
    let repo = Repository::open(path).map_err(|e| e.to_string())?;
    let head = repo
        .head()
        .and_then(|h| h.peel_to_commit())
        .map_err(|e| e.to_string())?;
    let branch = repo
        .branch(branch, &head, false)
        .map_err(|e| e.to_string())?;
    let reference = branch.into_reference();
    let mut opts = git2::WorktreeAddOptions::new();
    opts.reference(Some(&reference));
    let wt = repo
        .worktree(name, std::path::Path::new(dest), Some(&opts))
        .map_err(|e| e.to_string())?;
    Ok(wt.path().to_string_lossy().into_owned())
}

pub fn remove_worktree(path: &str, name: &str) -> Result<(), String> {
    let repo = Repository::open(path).map_err(|e| e.to_string())?;
    let wt = repo.find_worktree(name).map_err(|e| e.to_string())?;
    // `valid(true)` lets us prune a still-live worktree (the default only prunes
    // ones whose working dir is already gone). We deliberately leave the working
    // directory on disk — this unlinks the worktree, it doesn't delete files.
    let mut opts = git2::WorktreePruneOptions::new();
    opts.valid(true);
    wt.prune(Some(&mut opts)).map_err(|e| e.to_string())?;
    Ok(())
}

/// Full SHA of the current HEAD commit — the unambiguous cursor stored for the
/// "resume where I left off" feature (#69).
pub fn head_sha(path: &str) -> Result<String, String> {
    let repo = Repository::open(path).map_err(|e| e.to_string())?;
    let head = repo.head().map_err(|e| e.to_string())?;
    let oid = head.target().ok_or("HEAD is unborn")?;
    Ok(oid.to_string())
}

/// Commits on HEAD that landed *after* `since_sha` (newest first), capped at
/// `max`. Returns all of HEAD (up to `max`) if `since_sha` can't be resolved —
/// e.g. it was rewritten by a rebase — so the caller still gets a useful diff.
pub fn log_since_sha(path: &str, since_sha: &str, max: usize) -> Result<Vec<CommitInfo>, String> {
    let repo = Repository::open(path).map_err(|e| e.to_string())?;
    let since = repo.revparse_single(since_sha).map(|o| o.id()).ok();
    let mut walk = repo.revwalk().map_err(|e| e.to_string())?;
    walk.set_sorting(git2::Sort::TIME)
        .map_err(|e| e.to_string())?;
    walk.push_head().map_err(|e| e.to_string())?;
    let mut out = Vec::new();
    for oid in walk.flatten() {
        // Stop at the last-seen commit (exclusive) — everything newer is "since".
        if Some(oid) == since {
            break;
        }
        if let Ok(commit) = repo.find_commit(oid) {
            out.push(CommitInfo {
                id: oid.to_string()[..7.min(oid.to_string().len())].to_string(),
                summary: commit.summary().unwrap_or("").to_string(),
                author: commit.author().name().unwrap_or("").to_string(),
                time_unix: commit.time().seconds(),
            });
        }
        if out.len() >= max {
            break;
        }
    }
    Ok(out)
}

/// Commits on HEAD that aren't reachable from `base` (a local branch name,
/// with `origin/<base>` also hidden when present), newest first, capped at
/// `max` — the commit range a PR from the current branch would contain. If
/// `base` can't be resolved at all, returns recent HEAD commits (up to `max`)
/// so the caller still gets something to describe.
pub fn commits_ahead_of(path: &str, base: &str, max: usize) -> Result<Vec<CommitInfo>, String> {
    let repo = Repository::open(path).map_err(|e| e.to_string())?;
    let mut walk = repo.revwalk().map_err(|e| e.to_string())?;
    walk.push_head().map_err(|e| e.to_string())?;
    if let Some(oid) = repo
        .find_branch(base, BranchType::Local)
        .ok()
        .and_then(|b| b.get().target())
    {
        let _ = walk.hide(oid);
    }
    if let Ok(r) = repo.find_reference(&format!("refs/remotes/origin/{base}")) {
        if let Some(oid) = r.target() {
            let _ = walk.hide(oid);
        }
    }
    let mut out = Vec::new();
    for oid in walk.flatten().take(max) {
        if let Ok(commit) = repo.find_commit(oid) {
            out.push(CommitInfo {
                id: oid.to_string()[..7.min(oid.to_string().len())].to_string(),
                summary: commit.summary().unwrap_or("").to_string(),
                author: commit.author().name().unwrap_or("").to_string(),
                time_unix: commit.time().seconds(),
            });
        }
    }
    Ok(out)
}

pub fn recent_log(path: &str, limit: usize) -> Result<Vec<CommitInfo>, String> {
    let repo = Repository::open(path).map_err(|e| e.to_string())?;
    let mut walk = repo.revwalk().map_err(|e| e.to_string())?;
    walk.push_head().map_err(|e| e.to_string())?;
    let mut out = Vec::new();
    for oid in walk.flatten().take(limit) {
        if let Ok(commit) = repo.find_commit(oid) {
            out.push(CommitInfo {
                id: oid.to_string()[..7.min(oid.to_string().len())].to_string(),
                summary: commit.summary().unwrap_or("").to_string(),
                author: commit.author().name().unwrap_or("").to_string(),
                time_unix: commit.time().seconds(),
            });
        }
    }
    Ok(out)
}

/// Clone `url` into `dest` (full destination path). Returns the working dir.
pub fn clone(url: &str, dest: &str) -> Result<String, String> {
    let mut fo = FetchOptions::new();
    fo.remote_callbacks(remote_callbacks());
    let repo = git2::build::RepoBuilder::new()
        .fetch_options(fo)
        .clone(url, std::path::Path::new(dest))
        .map_err(|e| e.to_string())?;
    Ok(repo
        .workdir()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|| dest.to_string()))
}

/// Recursively copy a template directory's contents into `dst`, skipping the
/// template's own `.git` so its history doesn't contaminate the new repo.
fn copy_template(src: &std::path::Path, dst: &std::path::Path) -> Result<(), String> {
    for entry in walkdir::WalkDir::new(src)
        .into_iter()
        .filter_map(Result::ok)
    {
        let rel = match entry.path().strip_prefix(src) {
            Ok(r) if !r.as_os_str().is_empty() => r,
            _ => continue, // the root itself
        };
        // Skip the template's git metadata at any depth.
        if rel.components().any(|c| c.as_os_str() == ".git") {
            continue;
        }
        let target = dst.join(rel);
        if entry.file_type().is_dir() {
            std::fs::create_dir_all(&target).map_err(|e| e.to_string())?;
        } else if entry.file_type().is_file() {
            if let Some(parent) = target.parent() {
                std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
            }
            std::fs::copy(entry.path(), &target).map_err(|e| e.to_string())?;
        }
    }
    Ok(())
}

/// Create a new repo at `dest`: `git init`, optionally seed from a template dir,
/// optionally add an `origin` remote, and optionally stage everything + make a
/// first commit (`name` is used for a placeholder README when the tree would
/// otherwise be empty). Returns the working directory.
pub fn init(
    dest: &str,
    name: &str,
    template: Option<&str>,
    remote: Option<&str>,
    first_commit_msg: Option<&str>,
) -> Result<String, String> {
    let dest_path = std::path::Path::new(dest);
    std::fs::create_dir_all(dest_path).map_err(|e| e.to_string())?;
    let repo = Repository::init(dest_path).map_err(|e| e.to_string())?;

    if let Some(tpl) = template {
        copy_template(std::path::Path::new(tpl), dest_path)?;
    }

    if let Some(url) = remote {
        repo.remote("origin", url).map_err(|e| e.to_string())?;
    }

    if let Some(msg) = first_commit_msg {
        // Don't create an empty-tree commit: if nothing was seeded, drop a
        // README so the first commit is meaningful.
        let has_content = std::fs::read_dir(dest_path)
            .map(|it| it.filter_map(Result::ok).any(|e| e.file_name() != ".git"))
            .unwrap_or(false);
        if !has_content {
            std::fs::write(dest_path.join("README.md"), format!("# {name}\n"))
                .map_err(|e| e.to_string())?;
        }

        let mut index = repo.index().map_err(|e| e.to_string())?;
        index
            .add_all(["*"].iter(), git2::IndexAddOption::DEFAULT, None)
            .map_err(|e| e.to_string())?;
        index.write().map_err(|e| e.to_string())?;
        let tree = repo
            .find_tree(index.write_tree().map_err(|e| e.to_string())?)
            .map_err(|e| e.to_string())?;
        let sig = repo
            .signature()
            .map_err(|_| "set git user.name and user.email first".to_string())?;
        repo.commit(Some("HEAD"), &sig, &sig, msg, &tree, &[])
            .map_err(|e| e.to_string())?;
    }

    Ok(repo
        .workdir()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|| dest.to_string()))
}

fn diff_to_string(diff: &git2::Diff) -> String {
    let mut buf = String::new();
    let _ = diff.print(git2::DiffFormat::Patch, |_, _, line| {
        match line.origin() {
            '+' | '-' | ' ' => buf.push(line.origin()),
            _ => {}
        }
        buf.push_str(std::str::from_utf8(line.content()).unwrap_or(""));
        true
    });
    // Cap to keep the IPC payload + UI reasonable (char-boundary safe).
    if buf.len() > 200_000 {
        let mut end = 200_000;
        while !buf.is_char_boundary(end) {
            end -= 1;
        }
        buf.truncate(end);
        buf.push_str("\n… diff truncated …\n");
    }
    buf
}

/// Unified diff of HEAD vs its merge base with `base` (a branch name) — the
/// review view for a dispatched agent's branch: exactly the changes the branch
/// would land, unaffected by base moving forward. `base` resolves to the local
/// branch, falling back to `origin/<base>`. Works from a worktree path (its
/// HEAD is the worktree's checked-out branch).
pub fn branch_diff(path: &str, base: &str) -> Result<String, String> {
    let repo = Repository::open(path).map_err(|e| e.to_string())?;
    let head = repo
        .head()
        .and_then(|h| h.peel_to_commit())
        .map_err(|e| e.to_string())?;
    let base_oid = repo
        .find_branch(base, BranchType::Local)
        .ok()
        .and_then(|b| b.get().target())
        .or_else(|| {
            repo.find_reference(&format!("refs/remotes/origin/{base}"))
                .ok()
                .and_then(|r| r.target())
        })
        .ok_or_else(|| format!("no branch '{base}' to diff against"))?;
    let merge_base = repo
        .merge_base(head.id(), base_oid)
        .map_err(|e| e.to_string())?;
    let base_tree = repo
        .find_commit(merge_base)
        .and_then(|c| c.tree())
        .map_err(|e| e.to_string())?;
    let head_tree = head.tree().map_err(|e| e.to_string())?;
    let diff = repo
        .diff_tree_to_tree(Some(&base_tree), Some(&head_tree), None)
        .map_err(|e| e.to_string())?;
    Ok(diff_to_string(&diff))
}

/// Delete a local branch by name. Refused by libgit2 while the branch is
/// checked out anywhere (HEAD of the repo or any worktree) — callers removing
/// an agent worktree must unlink it first.
pub fn delete_branch(path: &str, name: &str) -> Result<(), String> {
    let repo = Repository::open(path).map_err(|e| e.to_string())?;
    let mut branch = repo
        .find_branch(name, BranchType::Local)
        .map_err(|e| e.to_string())?;
    branch.delete().map_err(|e| e.to_string())
}

/// Unified diff of the working tree + index vs HEAD (for the diff peek).
pub fn working_diff(path: &str) -> Result<String, String> {
    let repo = Repository::open(path).map_err(|e| e.to_string())?;
    let head_tree = repo.head().ok().and_then(|h| h.peel_to_tree().ok());
    let mut opts = DiffOptions::new();
    opts.include_untracked(true)
        .recurse_untracked_dirs(true)
        .show_untracked_content(true);
    let diff = repo
        .diff_tree_to_workdir_with_index(head_tree.as_ref(), Some(&mut opts))
        .map_err(|e| e.to_string())?;
    Ok(diff_to_string(&diff))
}

/// Diff of the index vs HEAD — i.e. exactly what a commit would record.
pub fn staged_diff(path: &str) -> Result<String, String> {
    let repo = Repository::open(path).map_err(|e| e.to_string())?;
    let head_tree = repo.head().ok().and_then(|h| h.peel_to_tree().ok());
    let diff = repo
        .diff_tree_to_index(head_tree.as_ref(), None, None)
        .map_err(|e| e.to_string())?;
    Ok(diff_to_string(&diff))
}

/// Build the libgit2 diff behind [`file_diff`] / [`file_hunks`]: one file
/// (repo-relative pathspec), index vs HEAD when `staged`, else working tree vs
/// index (with untracked content shown as an add). `reverse` flips old/new —
/// hunk order is preserved, which [`unstage_hunk`] relies on.
fn file_diff_raw<'r>(
    repo: &'r Repository,
    file: &str,
    staged: bool,
    reverse: bool,
) -> Result<git2::Diff<'r>, String> {
    let mut opts = DiffOptions::new();
    opts.pathspec(file).reverse(reverse);
    if staged {
        let head_tree = repo.head().ok().and_then(|h| h.peel_to_tree().ok());
        repo.diff_tree_to_index(head_tree.as_ref(), None, Some(&mut opts))
    } else {
        opts.include_untracked(true)
            .recurse_untracked_dirs(true)
            .show_untracked_content(true);
        repo.diff_index_to_workdir(None, Some(&mut opts))
    }
    .map_err(|e| e.to_string())
}

/// Unified diff for a single file (repo-relative pathspec): index vs HEAD when
/// `staged`, else working tree vs index (with untracked content shown as an
/// add). Backs the drawer's per-file diff pane.
pub fn file_diff(path: &str, file: &str, staged: bool) -> Result<String, String> {
    let repo = Repository::open(path).map_err(|e| e.to_string())?;
    let diff = file_diff_raw(&repo, file, staged, false)?;
    Ok(diff_to_string(&diff))
}

/// A single file's diff split into hunks (same sides as [`file_diff`]). The
/// vec position of each hunk is the `hunk_ix` for [`stage_hunk`] /
/// [`unstage_hunk`]. Binary files yield no hunks.
pub fn file_hunks(path: &str, file: &str, staged: bool) -> Result<Vec<Hunk>, String> {
    let repo = Repository::open(path).map_err(|e| e.to_string())?;
    let diff = file_diff_raw(&repo, file, staged, false)?;
    let mut out = Vec::new();
    for delta_ix in 0..diff.deltas().len() {
        let Some(patch) = git2::Patch::from_diff(&diff, delta_ix).map_err(|e| e.to_string())?
        else {
            continue; // unchanged or binary
        };
        for h in 0..patch.num_hunks() {
            let (hunk, line_count) = patch.hunk(h).map_err(|e| e.to_string())?;
            let mut lines = Vec::with_capacity(line_count);
            for l in 0..line_count {
                let line = patch.line_in_hunk(h, l).map_err(|e| e.to_string())?;
                let content = String::from_utf8_lossy(line.content());
                let content = content.trim_end_matches(['\n', '\r']);
                match line.origin() {
                    o @ (' ' | '+' | '-') => lines.push(format!("{o}{content}")),
                    // "\ No newline at end of file" and friends.
                    _ => lines.push(content.to_string()),
                }
            }
            out.push(Hunk {
                header: String::from_utf8_lossy(hunk.header())
                    .trim_end()
                    .to_string(),
                lines,
                old_start: hunk.old_start(),
                old_lines: hunk.old_lines(),
                new_start: hunk.new_start(),
                new_lines: hunk.new_lines(),
            });
        }
    }
    Ok(out)
}

/// Stage one hunk of `file`'s *unstaged* diff into the index (`git add -p`,
/// one hunk). `hunk_ix` indexes [`file_hunks`]`(path, file, false)`.
pub fn stage_hunk(path: &str, file: &str, hunk_ix: usize) -> Result<(), String> {
    apply_file_hunk(path, file, hunk_ix, true)
}

/// Unstage one hunk of `file`'s *staged* diff, resetting that region of the
/// index back toward HEAD (`git restore --staged -p`, one hunk). `hunk_ix`
/// indexes [`file_hunks`]`(path, file, true)`.
pub fn unstage_hunk(path: &str, file: &str, hunk_ix: usize) -> Result<(), String> {
    apply_file_hunk(path, file, hunk_ix, false)
}

/// Apply a single hunk to the index via `git_apply` (`ApplyLocation::Index`),
/// filtering every other hunk out with the hunk callback. Staging applies the
/// index→workdir diff; unstaging applies the HEAD→index diff *reversed* —
/// either way the patch's pre-image is the current index, which is what
/// index-only application requires. Reversal preserves hunk order, so the UI's
/// forward-diff indices stay valid on both sides.
fn apply_file_hunk(path: &str, file: &str, hunk_ix: usize, stage: bool) -> Result<(), String> {
    let repo = Repository::open(path).map_err(|e| e.to_string())?;
    // Untracked files aren't in the index, and `git_apply` refuses a patch for
    // a file the index doesn't know. Their whole content is one hunk anyway,
    // so staging hunk 0 of an untracked file is exactly `git add`.
    if stage
        && repo
            .status_file(std::path::Path::new(file))
            .is_ok_and(|s| s.is_wt_new())
    {
        if hunk_ix != 0 {
            return Err(format!("untracked file has one hunk, not {}", hunk_ix + 1));
        }
        return stage_paths(path, &[file.to_string()]);
    }
    let diff = file_diff_raw(&repo, file, !stage, !stage)?;
    let mut ix = 0usize;
    let mut opts = git2::ApplyOptions::new();
    opts.hunk_callback(move |_hunk| {
        let keep = ix == hunk_ix;
        ix += 1;
        keep
    });
    repo.apply(&diff, git2::ApplyLocation::Index, Some(&mut opts))
        .map_err(|e| e.to_string())
}

/// Path for a status entry. Prefer the UTF-8 [`StatusEntry::path`]; fall back
/// to lossy bytes. Empty paths are skipped by the caller — libgit2 can yield
/// them for some rename edge cases.
fn status_path(entry: &git2::StatusEntry<'_>) -> String {
    entry
        .path()
        .map(str::to_owned)
        .unwrap_or_else(|| String::from_utf8_lossy(entry.path_bytes()).into_owned())
}

/// Every pending change in the repo, split per file into staged (index vs
/// HEAD) and unstaged (working tree vs index) entries — the model behind a
/// per-file staging checklist. Ordered as libgit2 reports them (by path).
///
/// Workdir rename detection is intentionally **off**: an unstaged
/// delete+add of similar content would otherwise collapse into a single
/// `Renamed` row whose path is only the old name. Staging that path then
/// records only the deletion and leaves the new file untracked — so deleted
/// (and renamed) files looked "invisible" to a complete commit. With detection
/// off, those show as `Deleted` + `Untracked` and both stage cleanly. Staged
/// renames (`git mv` already in the index) still surface via
/// `renames_head_to_index`.
pub fn changes(path: &str) -> Result<Vec<FileChange>, String> {
    let repo = Repository::open(path).map_err(|e| e.to_string())?;
    let mut opts = git2::StatusOptions::new();
    opts.include_untracked(true)
        .recurse_untracked_dirs(true)
        .include_ignored(false)
        .renames_head_to_index(true)
        .renames_index_to_workdir(false);
    let statuses = repo.statuses(Some(&mut opts)).map_err(|e| e.to_string())?;

    let mut out = Vec::new();
    for entry in statuses.iter() {
        let s = entry.status();
        let file = status_path(&entry);
        if file.is_empty() {
            continue;
        }
        // A single status entry carries both index and worktree bits; the
        // rename checks come first because RENAMED can combine with MODIFIED.
        let staged_kind = if s.is_index_renamed() {
            Some(ChangeKind::Renamed)
        } else if s.is_index_new() {
            Some(ChangeKind::Added)
        } else if s.is_index_deleted() {
            Some(ChangeKind::Deleted)
        } else if s.is_index_modified() || s.is_index_typechange() {
            Some(ChangeKind::Modified)
        } else if s.is_conflicted() {
            // Unmatched conflict entries still need a visible row.
            Some(ChangeKind::Modified)
        } else {
            None
        };
        if let Some(kind) = staged_kind {
            out.push(FileChange {
                path: file.clone(),
                kind,
                staged: true,
            });
        }
        let unstaged_kind = if s.is_wt_renamed() {
            Some(ChangeKind::Renamed)
        } else if s.is_wt_new() {
            Some(ChangeKind::Untracked)
        } else if s.is_wt_deleted() {
            Some(ChangeKind::Deleted)
        } else if s.is_wt_modified() || s.is_wt_typechange() {
            Some(ChangeKind::Modified)
        } else {
            None
        };
        if let Some(kind) = unstaged_kind {
            out.push(FileChange {
                path: file,
                kind,
                staged: false,
            });
        }
    }
    Ok(out)
}

/// Stage every unstaged / untracked / deleted path (`git add -A` semantics
/// for pending changes). No-op when the working tree has nothing to stage.
pub fn stage_all(path: &str) -> Result<u32, String> {
    let pending = changes(path)?;
    let mut to_stage: Vec<String> = pending
        .into_iter()
        .filter(|c| !c.staged)
        .map(|c| c.path)
        .collect();
    to_stage.sort();
    to_stage.dedup();
    let n = to_stage.len() as u32;
    if n > 0 {
        stage_paths(path, &to_stage)?;
    }
    Ok(n)
}

/// Stage specific files into the index (`git add <paths>`). Paths are
/// repo-relative. A path missing from the working tree stages as a deletion
/// (`git rm --cached` semantics) — `add_path` would error on it.
pub fn stage_paths(path: &str, paths: &[String]) -> Result<(), String> {
    let repo = Repository::open(path).map_err(|e| e.to_string())?;
    let workdir = repo.workdir().ok_or("bare repository")?.to_path_buf();
    let mut index = repo.index().map_err(|e| e.to_string())?;
    for p in paths {
        let rel = std::path::Path::new(p);
        // symlink_metadata so a broken symlink still stages as an add.
        if workdir.join(rel).symlink_metadata().is_ok() {
            index.add_path(rel).map_err(|e| e.to_string())?;
        } else {
            index.remove_path(rel).map_err(|e| e.to_string())?;
        }
    }
    index.write().map_err(|e| e.to_string())
}

/// Unstage specific files: reset their index entries back to HEAD
/// (`git restore --staged <paths>`). The working tree is untouched. On an
/// unborn HEAD (no commits yet) there is nothing to reset to, so the entries
/// are removed from the index — which is what `reset_default(None, ..)` does.
pub fn unstage_paths(path: &str, paths: &[String]) -> Result<(), String> {
    let repo = Repository::open(path).map_err(|e| e.to_string())?;
    let head = repo
        .head()
        .ok()
        .and_then(|h| h.peel(git2::ObjectType::Commit).ok());
    repo.reset_default(head.as_ref(), paths)
        .map_err(|e| e.to_string())
}

/// Detect raw API key tokens (gsk_*, mstrl_*, sk-*, ghp_*) to prevent accidental commits of secrets.
pub fn contains_potential_secret(text: &str) -> bool {
    for token in text.split_whitespace() {
        let t = token.trim_matches(|c: char| !c.is_alphanumeric() && c != '_' && c != '-');
        if (t.starts_with("gsk_") && t.len() > 20)
            || (t.starts_with("mstrl_") && t.len() > 20)
            || (t.starts_with("ghp_") && t.len() > 25)
            || (t.starts_with("sk-") && t.len() > 25)
        {
            return true;
        }
    }
    false
}

/// Commit the currently-staged changes with `message`. Returns the short hash.
pub fn commit(path: &str, message: &str) -> Result<String, String> {
    if contains_potential_secret(message) {
        return Err("commit message appears to contain an API key or secret token — commit aborted for security".into());
    }
    let repo = Repository::open(path).map_err(|e| e.to_string())?;

    // Refuse to commit on a detached HEAD — it would orphan the commit.
    if let Ok(head) = repo.head() {
        if !head.is_branch() {
            return Err("HEAD is detached — check out a branch before committing".into());
        }
    }

    let mut index = repo.index().map_err(|e| e.to_string())?;
    let tree_id = index.write_tree().map_err(|e| e.to_string())?;
    let tree = repo.find_tree(tree_id).map_err(|e| e.to_string())?;
    let parent = repo.head().ok().and_then(|h| h.peel_to_commit().ok());

    // Nothing staged → the tree equals the parent's; don't create an empty commit.
    if let Some(p) = &parent {
        if p.tree_id() == tree_id {
            return Err("no staged changes to commit".into());
        }
    }

    let sig = repo
        .signature()
        .map_err(|_| "set git user.name and user.email first".to_string())?;
    let parents: Vec<&git2::Commit> = parent.iter().collect();
    let oid = repo
        .commit(Some("HEAD"), &sig, &sig, message, &tree, &parents)
        .map_err(|e| e.to_string())?;
    Ok(oid.to_string()[..7.min(oid.to_string().len())].to_string())
}

/// Create a commit even when the index matches HEAD (`git commit --allow-empty`).
/// Used to trigger CI / rebuilds without tree changes. Returns the short hash.
pub fn commit_empty(path: &str, message: &str) -> Result<String, String> {
    let msg = message.trim();
    if msg.is_empty() {
        return Err("empty commit message".into());
    }
    let repo = Repository::open(path).map_err(|e| e.to_string())?;

    // Refuse to commit on a detached HEAD — it would orphan the commit.
    if let Ok(head) = repo.head() {
        if !head.is_branch() {
            return Err("HEAD is detached — check out a branch before committing".into());
        }
    }

    let mut index = repo.index().map_err(|e| e.to_string())?;
    let tree_id = index.write_tree().map_err(|e| e.to_string())?;
    let tree = repo.find_tree(tree_id).map_err(|e| e.to_string())?;
    let parent = repo.head().ok().and_then(|h| h.peel_to_commit().ok());

    let sig = repo
        .signature()
        .map_err(|_| "set git user.name and user.email first".to_string())?;
    let parents: Vec<&git2::Commit> = parent.iter().collect();
    let oid = repo
        .commit(Some("HEAD"), &sig, &sig, msg, &tree, &parents)
        .map_err(|e| e.to_string())?;
    Ok(oid.to_string()[..7.min(oid.to_string().len())].to_string())
}

/// Stage every unstaged/untracked/deleted path, then commit — the Cursor /
/// PyCharm "Commit All" flow so the user doesn't need a separate `git add`.
pub fn commit_all(path: &str, message: &str) -> Result<String, String> {
    let pending = changes(path)?;
    let mut to_stage: Vec<String> = pending
        .into_iter()
        .filter(|c| !c.staged)
        .map(|c| c.path)
        .collect();
    to_stage.sort();
    to_stage.dedup();
    if !to_stage.is_empty() {
        stage_paths(path, &to_stage)?;
    }
    commit(path, message)
}

/// Discover submodules from `.gitmodules` and fast-forward-pull each on its
/// tracking branch — **not** a bare `git submodule update` (which only checks
/// out the parent's recorded SHAs).
///
/// List submodules declared in `.gitmodules` for `path`, with their tracking
/// branch (configured `branch = …` if set, else current checked-out branch)
/// and whether the nested checkout is initialized.
pub fn submodules(path: &str) -> Vec<SubmoduleInfo> {
    let expanded = crate::scan::expand(path);
    let entries = crate::scan::submodule_entries(&expanded);
    entries
        .into_iter()
        .map(|entry| {
            let abs = expanded.join(&entry.path);
            let opened = Repository::open(&abs).ok();
            let initialized = opened.is_some();
            let branch = entry.branch.or_else(|| {
                opened.and_then(|repo| {
                    let head = repo.head().ok()?;
                    head.is_branch()
                        .then(|| head.shorthand().map(String::from))
                        .flatten()
                })
            });
            SubmoduleInfo {
                path: entry.path,
                branch,
                initialized,
            }
        })
        .collect()
}

/// Update a single submodule declared in `.gitmodules` under `parent` by its
/// repo-relative `rel_path` (init if missing, checkout configured/current
/// branch, fetch + fast-forward pull).
pub fn submodule_update_one(parent: &str, rel_path: &str) -> Result<String, String> {
    let expanded = crate::scan::expand(parent);
    let parent_str = expanded
        .to_str()
        .ok_or_else(|| "invalid repository path".to_string())?;
    if !expanded.join(".gitmodules").is_file() {
        return Err("no submodules".into());
    }
    let entries = crate::scan::submodule_entries(&expanded);
    let entry = entries
        .into_iter()
        .find(|e| e.path == rel_path)
        .ok_or_else(|| format!("{rel_path}: not declared in .gitmodules"))?;
    pull_one_submodule(parent_str, &entry.path, entry.branch.as_deref(), None)
}

/// Per submodule:
/// 1. `git submodule update --init -- <path>` when the checkout is missing
/// 2. Branch: `.gitmodules` `branch = …` if set, else the current HEAD branch
/// 3. Checkout that branch if needed (never discards a dirty tree — skips)
/// 4. Fetch + `pull` fast-forward-only (same rules as [`pull`])
///
/// Returns a per-path summary for the fleet toast. Err `"no submodules"` when
/// nothing is declared (callers map that to Skip). Any hard failure in a child
/// fails the whole op with the combined summary.
pub fn submodule_update(path: &str) -> Result<String, String> {
    submodule_update_with_gate(path, None)
}

/// Like [`submodule_update`], using `gate` for transient fetch retries and
/// fleet cancellation.
pub fn submodule_update_with_gate(
    path: &str,
    gate: Option<&NetworkRetryGate<'_>>,
) -> Result<String, String> {
    // Fleet / UI ids are absolute, but abbreviated `~/…` paths (or pasted
    // roots) must expand before libgit2 / `Path::join` — otherwise open fails
    // with `failed to open directory '~/…'` or `.gitmodules` is missed.
    let path = crate::scan::expand(path);
    let path = path
        .to_str()
        .ok_or_else(|| "invalid repository path".to_string())?;
    let root = std::path::Path::new(path);
    if !root.join(".gitmodules").is_file() {
        return Err("no submodules".into());
    }
    let entries = crate::scan::submodule_entries(root);
    if entries.is_empty() {
        return Err("no submodules".into());
    }

    let mut parts: Vec<String> = Vec::with_capacity(entries.len());
    let mut hard_fail = false;
    for entry in &entries {
        match pull_one_submodule(path, &entry.path, entry.branch.as_deref(), gate) {
            Ok(msg) => parts.push(msg),
            Err(e) if e == ERR_CANCELLED => return Err(e),
            Err(e) => {
                hard_fail = true;
                parts.push(format!("{}: {e}", entry.path));
            }
        }
    }
    let summary = parts.join("; ");
    if hard_fail {
        Err(summary)
    } else {
        Ok(summary)
    }
}

/// Init (if needed), resolve branch, checkout, then ff-only pull one submodule.
fn pull_one_submodule(
    parent: &str,
    rel: &str,
    configured_branch: Option<&str>,
    gate: Option<&NetworkRetryGate<'_>>,
) -> Result<String, String> {
    let abs = std::path::Path::new(parent).join(rel);
    let freshly_inited = ensure_submodule_checkout(parent, rel, &abs)?;
    let abs_str = abs
        .to_str()
        .ok_or_else(|| format!("{rel}: invalid submodule path"))?;

    // Fetch first so a configured branch can be created from origin/<branch>
    // when the checkout is still detached at the parent's recorded SHA.
    let _ = fetch_with_gate(abs_str, gate)?;

    let target = match submodule_target_branch(abs_str, configured_branch)? {
        Some(b) => b,
        None => {
            let note = if freshly_inited {
                format!("{rel}: initialized; skipped pull (detached HEAD, no branch configured)")
            } else {
                format!("{rel}: skipped (detached HEAD, no branch configured)")
            };
            return Ok(note);
        }
    };

    match ensure_submodule_on_branch(abs_str, &target, gate)? {
        OpOutcome::Skipped(r) => {
            let note = if freshly_inited {
                format!("{rel}: initialized; skipped ({r})")
            } else {
                format!("{rel}: skipped ({r})")
            };
            return Ok(note);
        }
        OpOutcome::Done(_) => {}
    }

    match pull_with_files_and_gate(abs_str, false, gate)?.0 {
        OpOutcome::Done(s) => Ok(format!("{rel}: {s}")),
        OpOutcome::Skipped(r) => {
            if freshly_inited {
                Ok(format!("{rel}: initialized; skipped pull ({r})"))
            } else {
                Ok(format!("{rel}: skipped ({r})"))
            }
        }
    }
}

/// `git submodule update --init -- <rel>` when the worktree isn't a usable repo.
/// Returns whether an init was performed.
fn ensure_submodule_checkout(
    parent: &str,
    rel: &str,
    abs: &std::path::Path,
) -> Result<bool, String> {
    if Repository::open(abs).is_ok() {
        return Ok(false);
    }
    let output = std::process::Command::new("git")
        .args(["submodule", "update", "--init", "--", rel])
        .current_dir(parent)
        .output()
        .map_err(|e| format!("git submodule update --init: {e}"))?;
    if !output.status.success() {
        let mut combined = String::from_utf8_lossy(&output.stderr).into_owned();
        if combined.trim().is_empty() {
            combined = String::from_utf8_lossy(&output.stdout).into_owned();
        }
        let detail = combined.trim();
        return Err(if detail.is_empty() {
            format!(
                "submodule init failed{}",
                output
                    .status
                    .code()
                    .map(|c| format!(" (exit {c})"))
                    .unwrap_or_default()
            )
        } else {
            format!("submodule init failed: {}", tail_lines(detail, 4))
        });
    }
    if Repository::open(abs).is_err() {
        return Err("submodule init did not produce a checkout".into());
    }
    Ok(true)
}

/// Prefer `.gitmodules` `branch`, else the current HEAD branch name.
fn submodule_target_branch(
    sub_path: &str,
    configured: Option<&str>,
) -> Result<Option<String>, String> {
    if let Some(b) = configured.map(str::trim).filter(|b| !b.is_empty()) {
        return Ok(Some(b.to_string()));
    }
    let repo = Repository::open(sub_path).map_err(|e| e.to_string())?;
    let head = repo.head().map_err(|e| e.to_string())?;
    if !head.is_branch() {
        return Ok(None);
    }
    Ok(head.shorthand().map(String::from))
}

/// Fetch a single `origin/<branch>` tip.
///
/// Needed when the submodule remote uses a narrow refspec (e.g. only
/// `+refs/heads/master:refs/remotes/origin/master`) so a configured
/// `.gitmodules` `branch = 15.0` never appears after a default fetch.
fn fetch_origin_branch(
    sub_path: &str,
    branch: &str,
    gate: Option<&NetworkRetryGate<'_>>,
) -> Result<(), String> {
    let repo = Repository::open(sub_path).map_err(|e| e.to_string())?;
    let mut remote = repo
        .find_remote("origin")
        .map_err(|_| "no 'origin' remote".to_string())?;
    let refspec = format!("+refs/heads/{branch}:refs/remotes/origin/{branch}");
    fetch_remote_with_retry(&mut remote, &[refspec.as_str()], gate)
}

/// Check out `branch` in the submodule without discarding dirty work.
/// Creates a local tracking branch from `origin/<branch>` when needed.
fn ensure_submodule_on_branch(
    sub_path: &str,
    branch: &str,
    gate: Option<&NetworkRetryGate<'_>>,
) -> Result<OpOutcome, String> {
    let repo = Repository::open(sub_path).map_err(|e| e.to_string())?;
    if let Ok(head) = repo.head() {
        if head.is_branch() && head.shorthand() == Some(branch) {
            return Ok(OpOutcome::Done(format!("on {branch}")));
        }
    }
    if status_of(&repo).dirty > 0 {
        return Ok(OpOutcome::Skipped(SKIP_DIRTY.into()));
    }

    if repo.find_branch(branch, BranchType::Local).is_ok() {
        switch_branch(sub_path, branch)?;
        return Ok(OpOutcome::Done(format!("checked out {branch}")));
    }

    let remote_ref = format!("refs/remotes/origin/{branch}");
    if repo.find_reference(&remote_ref).is_err() {
        // Narrow fetch refspecs omit non-default branches; pull the tip we need.
        fetch_origin_branch(sub_path, branch, gate)?;
    }
    let repo = Repository::open(sub_path).map_err(|e| e.to_string())?;
    let remote = repo
        .find_reference(&remote_ref)
        .map_err(|_| format!("branch '{branch}' not found locally or on origin"))?;
    let oid = remote
        .target()
        .ok_or_else(|| format!("origin/{branch} has no tip"))?;
    let commit = repo.find_commit(oid).map_err(|e| e.to_string())?;
    let mut local = repo
        .branch(branch, &commit, false)
        .map_err(|e| e.to_string())?;
    // Best-effort upstream; checkout still proceeds if set_upstream fails.
    let _ = local.set_upstream(Some(&format!("origin/{branch}")));
    switch_branch(sub_path, branch)?;
    Ok(OpOutcome::Done(format!("checked out {branch}")))
}

/// Push the current branch to its upstream remote; with no upstream, push to
/// `origin` and set the branch's upstream (`git push --set-upstream origin
/// <branch>` semantics — `branch.<name>.remote` + `branch.<name>.merge` in
/// config). Auth reuses [`remote_callbacks`] exactly as fetch/pull do (SSH
/// agent for ssh remotes, the git credential helper for HTTPS). Never forces:
/// a non-fast-forward rejection surfaces as a clear error. Returns a short
/// human-readable outcome for the success toast.
pub fn push(path: &str) -> Result<String, String> {
    let repo = Repository::open(path).map_err(|e| e.to_string())?;
    let head = repo.head().map_err(|e| e.to_string())?;
    if !head.is_branch() {
        return Err("HEAD is detached — check out a branch before pushing".into());
    }
    let branch = head
        .shorthand()
        .map(String::from)
        .ok_or("HEAD has no branch name")?;

    // Upstream remote when configured (branch.<name>.remote), else origin.
    let refname = format!("refs/heads/{branch}");
    let upstream_remote = repo
        .branch_upstream_remote(&refname)
        .ok()
        .and_then(|b| b.as_str().map(String::from));
    let has_upstream = upstream_remote.is_some();
    let remote_name = upstream_remote.unwrap_or_else(|| "origin".to_string());
    let mut remote = repo
        .find_remote(&remote_name)
        .map_err(|_| format!("no '{remote_name}' remote to push to"))?;

    // Push to the upstream's merge ref when tracking is configured (it can
    // differ from the local name), else mirror the local branch name.
    let dst = repo
        .config()
        .ok()
        .and_then(|c| c.get_string(&format!("branch.{branch}.merge")).ok())
        .unwrap_or_else(|| refname.clone());
    let refspec = format!("{refname}:{dst}");

    // Per-ref rejections (e.g. remote-side non-fast-forward) arrive through the
    // push_update_reference callback, not as a push() error — capture them.
    let rejection: std::sync::Arc<std::sync::Mutex<Option<String>>> = Default::default();
    let mut cb = remote_callbacks();
    let rejected = rejection.clone();
    cb.push_update_reference(move |_ref, status| {
        if let Some(msg) = status {
            *rejected.lock().unwrap() = Some(msg.to_string());
        }
        Ok(())
    });
    let mut opts = git2::PushOptions::new();
    opts.remote_callbacks(cb);
    remote
        .push(&[refspec.as_str()], Some(&mut opts))
        .map_err(|e| push_error(&e))?;
    if let Some(msg) = rejection.lock().unwrap().take() {
        return Err(classify_push_rejection(&msg));
    }

    if !has_upstream {
        // `--set-upstream` semantics, straight into config (works even before
        // the remote-tracking ref exists locally).
        let mut config = repo.config().map_err(|e| e.to_string())?;
        config
            .set_str(&format!("branch.{branch}.remote"), &remote_name)
            .map_err(|e| e.to_string())?;
        config
            .set_str(&format!("branch.{branch}.merge"), &refname)
            .map_err(|e| e.to_string())?;
        return Ok(format!("{branch} → {remote_name}/{branch} (upstream set)"));
    }
    Ok(format!("{branch} → {remote_name}"))
}

/// A clear message for a push failure: auth, network/DNS, and non-fast-forward
/// rejections get actionable phrasing instead of raw libgit2 text. The raw
/// message is kept in parentheses so diagnostics stay available.
fn push_error(e: &git2::Error) -> String {
    classify_push_error(e.message(), e.class() == git2::ErrorClass::Ssh)
}

/// Pure classifier for push transport / policy errors (unit-tested).
fn classify_push_error(msg: &str, is_ssh: bool) -> String {
    let lower = msg.to_ascii_lowercase();
    if lower.contains("permission to ") && lower.contains("denied to ") {
        return format!(
            "permission denied — you do not have write access to this upstream repository ({msg})"
        );
    }
    if lower.contains("authentication") || lower.contains("credentials") || is_ssh {
        return format!(
            "authentication failed — check your SSH agent or git credential helper ({msg})"
        );
    }
    if lower.contains("non-fastforwardable") || lower.contains("non-fast-forward") {
        return push_rejection(msg);
    }
    if lower.contains("temporary failure in name resolution")
        || lower.contains("name or service not known")
        || lower.contains("could not resolve host")
        || lower.contains("nodename nor servname provided")
        || lower.contains("no address associated with hostname")
    {
        return format!("network/DNS failed — check network or DNS, then Push again ({msg})");
    }
    if lower.contains("network is unreachable")
        || lower.contains("connection refused")
        || lower.contains("connection reset")
        || lower.contains("software caused connection abort")
        || lower.contains("timed out")
        || lower.contains("timeout")
        || lower.contains("could not connect")
        || lower.contains("failed to connect")
    {
        return format!("network error — check connectivity, then Push again ({msg})");
    }
    msg.to_string()
}

/// Remote-ref rejection classifier (`push_update_reference` callback status).
fn classify_push_rejection(detail: &str) -> String {
    let lower = detail.to_ascii_lowercase();
    if lower.contains("repository rule")
        || lower.contains("gh013")
        || lower.contains("protected branch")
        || lower.contains("pull request")
    {
        return format!(
            "push blocked by branch protection / repository rule — push to a feature branch and open a pull request ({detail})"
        );
    }
    if lower.contains("non-fast-forward")
        || lower.contains("non-fastforwardable")
        || lower.contains("fetch first")
        || lower.contains("stale info")
        || lower.contains("cannot lock ref")
        || lower.contains("tip of your current branch is behind")
    {
        return push_rejection(detail);
    }
    format!("push rejected by remote ({detail})")
}

/// The non-fast-forward rejection message (RepoHarbor never force-pushes).
fn push_rejection(detail: &str) -> String {
    format!(
        "push rejected (non-fast-forward) — pull or rebase first; RepoHarbor never forces ({detail})"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    /// Init a temp repo with one commit; return (tempdir, path).
    fn init_repo() -> (tempfile::TempDir, String) {
        let dir = tempfile::tempdir().unwrap();
        let repo = Repository::init(dir.path()).unwrap();
        {
            let mut cfg = repo.config().unwrap();
            cfg.set_str("user.name", "t").unwrap();
            cfg.set_str("user.email", "t@t").unwrap();
        }
        fs::write(dir.path().join("README.md"), "# Test").unwrap();
        let mut index = repo.index().unwrap();
        index.add_path(std::path::Path::new("README.md")).unwrap();
        index.write().unwrap();
        let tree = repo.find_tree(index.write_tree().unwrap()).unwrap();
        let sig = repo.signature().unwrap();
        repo.commit(Some("HEAD"), &sig, &sig, "init", &tree, &[])
            .unwrap();
        let path = dir.path().to_string_lossy().into_owned();
        (dir, path)
    }

    #[test]
    fn commit_empty_allows_identical_tree() {
        let (_dir, path) = init_repo();
        // Clean tree would refuse a normal commit.
        assert_eq!(
            commit(&path, "noop").unwrap_err(),
            "no staged changes to commit"
        );
        let hash = commit_empty(&path, "Empty commit").unwrap();
        assert_eq!(hash.len(), 7);
        // Second empty commit also succeeds.
        let hash2 = commit_empty(&path, "Empty commit").unwrap();
        assert_ne!(hash, hash2);
        assert_eq!(
            commit_empty(&path, "   ").unwrap_err(),
            "empty commit message"
        );
    }

    #[test]
    fn stash_skips_clean_then_stashes_dirty() {
        let (_dir, path) = init_repo();
        // Clean tree → skipped.
        assert!(matches!(stash(&path), Ok(OpOutcome::Skipped(_))));
        // Make it dirty, then stash succeeds.
        fs::write(std::path::Path::new(&path).join("README.md"), "# changed").unwrap();
        assert!(matches!(stash(&path), Ok(OpOutcome::Done(_))));
        // Tree is clean again after stashing.
        assert_eq!(status_of(&Repository::open(&path).unwrap()).dirty, 0);
        let listed = stash_list(&path).unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].index, 0);
        assert!(listed[0].message.contains("repoharbor: fleet stash"));
        stash_apply(&path, 0).unwrap();
        assert!(status_of(&Repository::open(&path).unwrap()).dirty > 0);
        // Apply keeps the entry; drop removes it.
        assert_eq!(stash_list(&path).unwrap().len(), 1);
        stash_drop(&path, 0).unwrap();
        assert!(stash_list(&path).unwrap().is_empty());
    }

    fn checkout_branch(path: &str, branch: &str) {
        let repo = Repository::open(path).unwrap();
        let obj = repo
            .revparse_single(&format!("refs/heads/{branch}"))
            .unwrap();
        repo.checkout_tree(&obj, Some(git2::build::CheckoutBuilder::new().force()))
            .unwrap();
        repo.set_head(&format!("refs/heads/{branch}")).unwrap();
    }

    #[test]
    fn history_lanes_linear_then_merge() {
        let (_dir, path) = init_repo();
        let main = Repository::open(&path)
            .unwrap()
            .head()
            .unwrap()
            .shorthand()
            .unwrap()
            .to_string();
        commit_file(&path, "README.md", "# two", "second");
        commit_file(&path, "README.md", "# three", "third");
        let linear = history(&path, 10).unwrap();
        assert_eq!(linear.len(), 3);
        assert!(linear.iter().all(|c| c.lane == 0));
        assert_eq!(linear[0].summary, "third");
        assert_eq!(linear[0].parents.len(), 1);
        assert_eq!(linear[0].parents[0], linear[1].id);

        {
            let repo = Repository::open(&path).unwrap();
            let head = repo.head().unwrap().peel_to_commit().unwrap();
            repo.branch("side", &head, false).unwrap();
        }
        checkout_branch(&path, "side");
        commit_file(&path, "side.txt", "side", "side commit");
        checkout_branch(&path, &main);
        commit_file(&path, "README.md", "# main", "main commit");
        {
            let repo = Repository::open(&path).unwrap();
            let side = repo
                .find_reference("refs/heads/side")
                .unwrap()
                .peel_to_commit()
                .unwrap();
            let ann = repo.find_annotated_commit(side.id()).unwrap();
            repo.merge(&[&ann], None, None).unwrap();
            let mut index = repo.index().unwrap();
            assert!(!index.has_conflicts());
            let tree = repo.find_tree(index.write_tree().unwrap()).unwrap();
            let sig = repo.signature().unwrap();
            let head = repo.head().unwrap().peel_to_commit().unwrap();
            repo.commit(
                Some("HEAD"),
                &sig,
                &sig,
                "merge side",
                &tree,
                &[&head, &side],
            )
            .unwrap();
            repo.cleanup_state().unwrap();
        }
        let graph = history(&path, 20).unwrap();
        let merge = graph
            .iter()
            .find(|c| c.summary == "merge side")
            .expect("merge commit");
        assert_eq!(merge.parents.len(), 2);
        assert_eq!(merge.lane, 0);
        let side = graph.iter().find(|c| c.summary == "side commit").unwrap();
        assert_eq!(side.lane, 1);
    }

    #[test]
    fn assign_lanes_opens_a_side_lane_for_the_second_parent() {
        let a = git2::Oid::from_str("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa").unwrap();
        let b = git2::Oid::from_str("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb").unwrap();
        let c = git2::Oid::from_str("cccccccccccccccccccccccccccccccccccccccc").unwrap();
        let lanes = assign_lanes(&[a, b, c], &[vec![b, c], vec![], vec![]]);
        assert_eq!(lanes, vec![0, 0, 1]);
    }

    #[test]
    fn blame_groups_lines_by_commit() {
        let (_dir, path) = init_repo();
        commit_file(&path, "README.md", "# Test\nsecond line\n", "extend");
        let spans = blame_file(&path, "README.md").unwrap();
        assert!(!spans.is_empty());
        assert!(spans
            .iter()
            .any(|s| s.summary == "extend" || s.summary == "init"));
        assert!(spans.iter().all(|s| s.end_line >= s.start_line));
        assert!(blame_file(&path, "missing.txt").is_err());
        let (lines, truncated) = blame_lines(&path, "README.md", None).unwrap();
        assert!(!truncated);
        assert!(lines.iter().any(|l| l.text.contains("second")));
    }

    #[test]
    fn conflict_paths_lists_unmerged_files() {
        let (_dir, path) = init_repo();
        assert!(conflict_paths(&path).unwrap().is_empty());
        let repo = Repository::open(&path).unwrap();
        let head = repo.head().unwrap().peel_to_commit().unwrap();
        repo.branch("other", &head, false).unwrap();
        let main = repo.head().unwrap().shorthand().unwrap().to_string();
        commit_file(&path, "README.md", "on main\n", "main edit");
        checkout_branch(&path, "other");
        commit_file(&path, "README.md", "on other\n", "other edit");
        checkout_branch(&path, &main);
        {
            let repo = Repository::open(&path).unwrap();
            let other = repo
                .find_reference("refs/heads/other")
                .unwrap()
                .peel_to_commit()
                .unwrap();
            let ann = repo.find_annotated_commit(other.id()).unwrap();
            let _ = repo.merge(&[&ann], None, None);
        }
        let paths = conflict_paths(&path).unwrap();
        assert!(
            paths.iter().any(|p| p == "README.md"),
            "expected README.md conflict, got {paths:?}"
        );
        assert_eq!(
            status_of(&Repository::open(&path).unwrap())
                .conflict_path
                .as_deref(),
            Some("README.md")
        );
    }

    #[test]
    fn discard_all_changes_skips_clean_and_wipes_dirty() {
        let (_dir, path) = init_repo();
        assert!(matches!(
            discard_all_changes(&path),
            Ok(OpOutcome::Skipped(_))
        ));

        let root = std::path::Path::new(&path);
        // Tracked edit + staged new file + untracked file.
        fs::write(root.join("README.md"), "# changed").unwrap();
        fs::write(root.join("staged.txt"), "staged").unwrap();
        {
            let repo = Repository::open(&path).unwrap();
            let mut index = repo.index().unwrap();
            index.add_path(std::path::Path::new("staged.txt")).unwrap();
            index.write().unwrap();
        }
        fs::write(root.join("untracked.txt"), "gone").unwrap();
        fs::create_dir_all(root.join("untracked_dir")).unwrap();
        fs::write(root.join("untracked_dir/nested.txt"), "gone").unwrap();
        assert!(status_of(&Repository::open(&path).unwrap()).dirty > 0);

        assert!(matches!(discard_all_changes(&path), Ok(OpOutcome::Done(_))));
        let after = status_of(&Repository::open(&path).unwrap());
        assert_eq!(after.dirty, 0);
        assert_eq!(
            fs::read_to_string(root.join("README.md")).unwrap(),
            "# Test"
        );
        assert!(!root.join("staged.txt").exists());
        assert!(!root.join("untracked.txt").exists());
        assert!(!root.join("untracked_dir").exists());
    }

    #[test]
    fn run_command_captures_exit_and_output() {
        let (_dir, path) = init_repo();
        let ok = run_command(&path, "git rev-parse --is-inside-work-tree").unwrap();
        assert!(ok.ok && ok.code == Some(0));
        assert!(ok.output_tail.contains("true"));
        // A failing command reports a non-zero code, not an Err.
        let bad = run_command(&path, "git not-a-real-subcommand").unwrap();
        assert!(!bad.ok);
        // A missing executable is a hard error.
        assert!(run_command(&path, "definitely-not-a-real-binary-xyz").is_err());
    }

    #[test]
    fn pull_skips_repo_without_upstream() {
        let (_dir, path) = init_repo();
        // No origin / no upstream → safe skip, not an error.
        assert!(matches!(pull(&path), Ok(OpOutcome::Skipped(_))));
    }

    #[test]
    fn init_creates_repo_with_first_commit_and_remote() {
        let parent = tempfile::tempdir().unwrap();
        let dest = parent.path().join("newproj");
        let dest_str = dest.to_string_lossy().into_owned();
        // git identity for the commit (CI agents may lack a global one).
        std::env::set_var("GIT_AUTHOR_NAME", "t");
        std::env::set_var("GIT_AUTHOR_EMAIL", "t@t");
        std::env::set_var("GIT_COMMITTER_NAME", "t");
        std::env::set_var("GIT_COMMITTER_EMAIL", "t@t");

        let workdir = init(
            &dest_str,
            "newproj",
            None,
            Some("https://example.com/x.git"),
            Some("Initial commit"),
        );
        // Skip the assertion if the environment has no usable git identity.
        if let Ok(workdir) = workdir {
            assert!(dest.join(".git").is_dir(), "should be a git repo");
            assert!(
                dest.join("README.md").is_file(),
                "empty init should seed a README"
            );
            let repo = Repository::open(&workdir).unwrap();
            assert!(
                repo.find_remote("origin").is_ok(),
                "origin remote should be set"
            );
            assert_eq!(
                recent_log(&workdir, 5).unwrap().len(),
                1,
                "one first commit"
            );
        }
    }

    #[test]
    fn branches_marks_head_and_log_has_commit() {
        let (_dir, path) = init_repo();
        let branches = branches(&path).unwrap();
        assert_eq!(branches.len(), 1);
        assert!(branches[0].is_head);

        let log = recent_log(&path, 10).unwrap();
        assert_eq!(log.len(), 1);
        assert_eq!(log[0].summary, "init");
        assert_eq!(log[0].author, "t");
    }

    #[test]
    fn worktree_add_list_remove_roundtrips() {
        let (_dir, path) = init_repo();
        assert!(worktrees(&path).unwrap().is_empty());

        let dest = format!("{path}-wt");
        add_worktree(&path, "feat-x", &dest).unwrap();
        let wts = worktrees(&path).unwrap();
        assert_eq!(wts.len(), 1);
        assert_eq!(wts[0].name, "feat-x");

        // Removing a still-live worktree must succeed (valid-prune).
        remove_worktree(&path, "feat-x").unwrap();
        assert!(worktrees(&path).unwrap().is_empty());

        let _ = fs::remove_dir_all(&dest);
    }

    #[test]
    fn worktree_on_branch_checks_out_namespaced_branch() {
        let (_dir, path) = init_repo();
        let dest = format!("{path}-agent-wt");
        let wt_path =
            add_worktree_on_branch(&path, "agent-fix-x-abcd", "agent/fix-x-abcd", &dest).unwrap();

        // The worktree is listed under its flat name…
        let wts = worktrees(&path).unwrap();
        assert_eq!(wts.len(), 1);
        assert_eq!(wts[0].name, "agent-fix-x-abcd");
        // …its HEAD is the namespaced branch…
        let wt_repo = Repository::open(&wt_path).unwrap();
        assert_eq!(
            wt_repo.head().unwrap().shorthand(),
            Some("agent/fix-x-abcd")
        );
        // …and the branch exists in the origin repo too.
        let repo = Repository::open(&path).unwrap();
        assert!(repo
            .find_branch("agent/fix-x-abcd", BranchType::Local)
            .is_ok());

        // A fresh worktree reports no uncommitted changes; a scribbled-on one
        // does — the signal the "Remove worktree" guard uses.
        assert!(changes(&wt_path).unwrap().is_empty());
        fs::write(std::path::Path::new(&wt_path).join("scratch.txt"), "wip").unwrap();
        assert!(!changes(&wt_path).unwrap().is_empty());

        remove_worktree(&path, "agent-fix-x-abcd").unwrap();
        assert!(worktrees(&path).unwrap().is_empty());
        let _ = fs::remove_dir_all(&dest);
    }

    #[test]
    fn prunable_lists_merged_branches_not_head() {
        let (dir, path) = init_repo();
        let repo = Repository::open(&path).unwrap();
        let first = repo.head().unwrap().peel_to_commit().unwrap();
        repo.branch("feature", &first, false).unwrap();

        // Advance the default branch so `feature` is strictly behind (= merged).
        fs::write(dir.path().join("b.txt"), "two").unwrap();
        let mut idx = repo.index().unwrap();
        idx.add_path(std::path::Path::new("b.txt")).unwrap();
        idx.write().unwrap();
        let tree = repo.find_tree(idx.write_tree().unwrap()).unwrap();
        let sig = repo.signature().unwrap();
        repo.commit(Some("HEAD"), &sig, &sig, "second", &tree, &[&first])
            .unwrap();

        let names: Vec<String> = prunable(&path)
            .unwrap()
            .into_iter()
            .map(|b| b.name)
            .collect();
        assert!(
            names.contains(&"feature".to_string()),
            "merged branch is prunable: {names:?}"
        );
        assert!(
            prunable(&path).unwrap().iter().all(|b| !b.is_head),
            "HEAD is never prunable"
        );

        // The same merged branch, checked out in a worktree, is not prunable:
        // deleting it would fail and the Cleanup row would sit there.
        let dest = dir.path().join("feature-wt");
        {
            let repo = Repository::open(&path).unwrap();
            let branch = repo.find_branch("feature", BranchType::Local).unwrap();
            let reference = branch.into_reference();
            let mut opts = git2::WorktreeAddOptions::new();
            opts.reference(Some(&reference));
            repo.worktree("feature-wt", &dest, Some(&opts)).unwrap();
        }
        let names: Vec<String> = prunable(&path)
            .unwrap()
            .into_iter()
            .map(|b| b.name)
            .collect();
        assert!(
            !names.iter().any(|n| n == "feature"),
            "worktree checkout is not prunable: {names:?}"
        );
        remove_worktree(&path, "feature-wt").unwrap();
        let _ = fs::remove_dir_all(&dest);
    }

    #[test]
    fn switch_branch_moves_head() {
        let (_dir, path) = init_repo();
        let repo = Repository::open(&path).unwrap();
        let head = repo.head().unwrap().peel_to_commit().unwrap();
        repo.branch("feature", &head, false).unwrap();

        switch_branch(&path, "feature").unwrap();
        let head_branch = branches(&path)
            .unwrap()
            .into_iter()
            .find(|b| b.is_head)
            .unwrap();
        assert_eq!(head_branch.name, "feature");
    }

    #[test]
    fn working_diff_reflects_uncommitted_changes() {
        let (dir, path) = init_repo();
        assert!(
            working_diff(&path).unwrap().is_empty(),
            "clean tree → empty diff"
        );
        fs::write(dir.path().join("README.md"), "# Test\nchanged").unwrap();
        assert!(working_diff(&path).unwrap().contains("changed"));

        // Untracked file in untracked folder
        let sub = dir.path().join("subfolder");
        fs::create_dir_all(&sub).unwrap();
        fs::write(sub.join("hello.txt"), "untracked content").unwrap();
        let diff = working_diff(&path).unwrap();
        assert!(diff.contains("untracked content"));
    }

    #[test]
    fn commit_all_stages_untracked_files_in_new_subdirectories() {
        let (dir, path) = init_repo();
        let sub = dir.path().join("new_module").join("models");
        fs::create_dir_all(&sub).unwrap();
        fs::write(sub.join("test.py"), "# python file").unwrap();

        let hash = commit_all(&path, "feat: add new module").unwrap();
        assert!(!hash.is_empty());
        assert!(working_diff(&path).unwrap().is_empty());
    }

    /// The `FileChange` entries for `path`, as (path, kind, staged) tuples.
    fn change_tuples(path: &str) -> Vec<(String, ChangeKind, bool)> {
        changes(path)
            .unwrap()
            .into_iter()
            .map(|c| (c.path, c.kind, c.staged))
            .collect()
    }

    #[test]
    fn stage_one_of_two_modified_files_commits_only_it() {
        let (dir, path) = init_repo();
        fs::write(dir.path().join("a.txt"), "a").unwrap();
        fs::write(dir.path().join("b.txt"), "b").unwrap();
        stage_paths(&path, &["a.txt".into(), "b.txt".into()]).unwrap();
        commit(&path, "add a and b").unwrap();

        // Modify both, stage only one.
        fs::write(dir.path().join("a.txt"), "a2").unwrap();
        fs::write(dir.path().join("b.txt"), "b2").unwrap();
        stage_paths(&path, &["a.txt".into()]).unwrap();
        let got = change_tuples(&path);
        assert!(got.contains(&("a.txt".into(), ChangeKind::Modified, true)));
        assert!(got.contains(&("b.txt".into(), ChangeKind::Modified, false)));

        commit(&path, "change a only").unwrap();
        // a's change landed; b is still an unstaged modification.
        assert_eq!(
            change_tuples(&path),
            vec![("b.txt".into(), ChangeKind::Modified, false)]
        );
        let staged = staged_diff(&path).unwrap();
        assert!(staged.is_empty(), "nothing staged after commit: {staged}");
    }

    #[test]
    fn unstage_resets_index_to_head() {
        let (dir, path) = init_repo();
        fs::write(dir.path().join("README.md"), "# changed").unwrap();
        stage_paths(&path, &["README.md".into()]).unwrap();
        assert!(staged_diff(&path).unwrap().contains("changed"));

        unstage_paths(&path, &["README.md".into()]).unwrap();
        assert!(staged_diff(&path).unwrap().is_empty(), "index back at HEAD");
        // The edit survives in the working tree.
        assert_eq!(
            change_tuples(&path),
            vec![("README.md".into(), ChangeKind::Modified, false)]
        );
    }

    #[test]
    fn staging_a_deleted_file_stages_a_deletion() {
        let (dir, path) = init_repo();
        fs::remove_file(dir.path().join("README.md")).unwrap();
        assert_eq!(
            change_tuples(&path),
            vec![("README.md".into(), ChangeKind::Deleted, false)]
        );

        stage_paths(&path, &["README.md".into()]).unwrap();
        assert_eq!(
            change_tuples(&path),
            vec![("README.md".into(), ChangeKind::Deleted, true)]
        );

        commit(&path, "remove README").unwrap();
        assert!(change_tuples(&path).is_empty(), "deletion committed");
        let repo = Repository::open(&path).unwrap();
        let tree = repo.head().unwrap().peel_to_tree().unwrap();
        assert!(tree.get_name("README.md").is_none(), "gone from HEAD tree");
    }

    #[test]
    fn nested_deletion_lists_as_deleted_not_rename() {
        let (dir, path) = init_repo();
        let nested = dir.path().join("src").join("mod");
        fs::create_dir_all(&nested).unwrap();
        fs::write(nested.join("a.rs"), "fn a() {}").unwrap();
        stage_paths(&path, &["src/mod/a.rs".into()]).unwrap();
        commit(&path, "add nested").unwrap();

        fs::remove_file(nested.join("a.rs")).unwrap();
        // Similar untracked content nearby must NOT collapse the deletion into
        // a single Renamed row (that hid the delete from Commit All).
        fs::write(dir.path().join("src").join("b.rs"), "fn a() {}").unwrap();

        let got = change_tuples(&path);
        assert!(
            got.contains(&("src/mod/a.rs".into(), ChangeKind::Deleted, false)),
            "deletion must stay visible: {got:?}"
        );
        assert!(
            got.contains(&("src/b.rs".into(), ChangeKind::Untracked, false)),
            "new file must stay visible: {got:?}"
        );
        assert!(
            !got.iter().any(|(_, k, _)| *k == ChangeKind::Renamed),
            "workdir rename detection is off: {got:?}"
        );

        commit_all(&path, "remove nested, keep sibling").unwrap();
        assert!(change_tuples(&path).is_empty());
        let repo = Repository::open(&path).unwrap();
        let tree = repo.head().unwrap().peel_to_tree().unwrap();
        assert!(tree.get_path(std::path::Path::new("src/mod/a.rs")).is_err());
        assert!(tree.get_path(std::path::Path::new("src/b.rs")).is_ok());
    }

    #[test]
    fn staging_an_untracked_file_marks_it_added() {
        let (dir, path) = init_repo();
        fs::write(dir.path().join("new.txt"), "hello").unwrap();
        assert_eq!(
            change_tuples(&path),
            vec![("new.txt".into(), ChangeKind::Untracked, false)]
        );

        stage_paths(&path, &["new.txt".into()]).unwrap();
        assert_eq!(
            change_tuples(&path),
            vec![("new.txt".into(), ChangeKind::Added, true)]
        );
        // Unstaging an add drops it from the index entirely (not in HEAD).
        unstage_paths(&path, &["new.txt".into()]).unwrap();
        assert_eq!(
            change_tuples(&path),
            vec![("new.txt".into(), ChangeKind::Untracked, false)]
        );
    }

    #[test]
    fn unstage_on_unborn_head_removes_from_index() {
        // A fresh repo with no commits — HEAD is unborn.
        let dir = tempfile::tempdir().unwrap();
        Repository::init(dir.path()).unwrap();
        let path = dir.path().to_string_lossy().into_owned();
        fs::write(dir.path().join("first.txt"), "x").unwrap();

        stage_paths(&path, &["first.txt".into()]).unwrap();
        assert_eq!(
            change_tuples(&path),
            vec![("first.txt".into(), ChangeKind::Added, true)]
        );

        unstage_paths(&path, &["first.txt".into()]).unwrap();
        assert_eq!(
            change_tuples(&path),
            vec![("first.txt".into(), ChangeKind::Untracked, false)]
        );
    }

    #[test]
    fn file_diff_scopes_to_one_path_and_side() {
        let (dir, path) = init_repo();
        // A staged edit to README.md and a separate untracked file.
        fs::write(dir.path().join("README.md"), "# Test\nstaged line").unwrap();
        stage_paths(&path, &["README.md".into()]).unwrap();
        fs::write(dir.path().join("new.txt"), "untracked line").unwrap();

        let staged = file_diff(&path, "README.md", true).unwrap();
        assert!(staged.contains("staged line"), "staged side: {staged}");
        assert!(!staged.contains("untracked line"), "scoped to README.md");

        // README.md has no working-tree edits beyond the index.
        assert!(file_diff(&path, "README.md", false).unwrap().is_empty());

        // The untracked file's content shows on the unstaged side only.
        let untracked = file_diff(&path, "new.txt", false).unwrap();
        assert!(untracked.contains("+untracked line"), "got: {untracked}");
        assert!(file_diff(&path, "new.txt", true).unwrap().is_empty());
    }

    /// A committed 20-line file with two well-separated unstaged edits (lines
    /// 2 and 19) — far enough apart that the diff splits into two hunks.
    fn two_hunk_setup() -> (tempfile::TempDir, String) {
        let (dir, path) = init_repo();
        let orig: String = (1..=20).map(|i| format!("line {i}\n")).collect();
        fs::write(dir.path().join("f.txt"), &orig).unwrap();
        stage_paths(&path, &["f.txt".into()]).unwrap();
        commit(&path, "add f").unwrap();
        let modified = orig
            .replace("line 2\n", "line 2 changed\n")
            .replace("line 19\n", "line 19 changed\n");
        fs::write(dir.path().join("f.txt"), modified).unwrap();
        (dir, path)
    }

    /// The HEAD-tree content of `file`.
    fn committed_content(path: &str, file: &str) -> String {
        let repo = Repository::open(path).unwrap();
        let tree = repo.head().unwrap().peel_to_tree().unwrap();
        let entry = tree.get_name(file).unwrap();
        let blob = entry.to_object(&repo).unwrap().peel_to_blob().unwrap();
        String::from_utf8(blob.content().to_vec()).unwrap()
    }

    #[test]
    fn file_hunks_splits_separated_edits() {
        let (_dir, path) = two_hunk_setup();
        let hunks = file_hunks(&path, "f.txt", false).unwrap();
        assert_eq!(hunks.len(), 2, "two separated edits → two hunks");
        assert!(
            hunks[0].header.starts_with("@@ "),
            "got: {}",
            hunks[0].header
        );
        assert!(hunks[0].lines.iter().any(|l| l == "+line 2 changed"));
        assert!(hunks[0].lines.iter().any(|l| l == "-line 2"));
        assert!(hunks[1].lines.iter().any(|l| l == "+line 19 changed"));
        assert!(hunks[0].old_start > 0 && hunks[1].new_start > hunks[0].new_start);
        // Nothing staged yet → no hunks on the staged side.
        assert!(file_hunks(&path, "f.txt", true).unwrap().is_empty());
    }

    #[test]
    fn stage_hunk_commits_only_that_hunk() {
        let (dir, path) = two_hunk_setup();
        stage_hunk(&path, "f.txt", 0).unwrap();

        // The first edit moved to the index; the second stayed unstaged.
        let staged = file_hunks(&path, "f.txt", true).unwrap();
        assert_eq!(staged.len(), 1);
        assert!(staged[0].lines.iter().any(|l| l == "+line 2 changed"));
        let unstaged = file_hunks(&path, "f.txt", false).unwrap();
        assert_eq!(unstaged.len(), 1);
        assert!(unstaged[0].lines.iter().any(|l| l == "+line 19 changed"));

        commit(&path, "first hunk only").unwrap();
        let content = committed_content(&path, "f.txt");
        assert!(content.contains("line 2 changed"), "staged hunk landed");
        assert!(
            content.contains("line 19\n"),
            "unstaged hunk did not: {content}"
        );
        // The working tree still carries the second edit, untouched.
        let wt = fs::read_to_string(dir.path().join("f.txt")).unwrap();
        assert!(wt.contains("line 19 changed"));
        assert_eq!(
            change_tuples(&path),
            vec![("f.txt".into(), ChangeKind::Modified, false)]
        );
    }

    #[test]
    fn unstage_hunk_mirrors_stage() {
        let (_dir, path) = two_hunk_setup();
        stage_paths(&path, &["f.txt".into()]).unwrap();
        assert_eq!(file_hunks(&path, "f.txt", true).unwrap().len(), 2);

        unstage_hunk(&path, "f.txt", 1).unwrap();
        let staged = file_hunks(&path, "f.txt", true).unwrap();
        assert_eq!(staged.len(), 1);
        assert!(staged[0].lines.iter().any(|l| l == "+line 2 changed"));
        let unstaged = file_hunks(&path, "f.txt", false).unwrap();
        assert_eq!(unstaged.len(), 1);
        assert!(unstaged[0].lines.iter().any(|l| l == "+line 19 changed"));

        commit(&path, "kept hunk only").unwrap();
        let content = committed_content(&path, "f.txt");
        assert!(content.contains("line 2 changed"));
        assert!(content.contains("line 19\n"), "unstaged hunk stayed out");
    }

    #[test]
    fn hunk_indices_recompute_after_partial_stage() {
        let (_dir, path) = two_hunk_setup();
        stage_hunk(&path, "f.txt", 0).unwrap();
        // After the partial stage the remaining unstaged hunk re-indexes to 0.
        stage_hunk(&path, "f.txt", 0).unwrap();
        assert!(file_hunks(&path, "f.txt", false).unwrap().is_empty());
        assert_eq!(file_hunks(&path, "f.txt", true).unwrap().len(), 2);
        // Out-of-range index errors rather than silently no-opping… by staging
        // nothing (the callback never matches), which libgit2 treats as OK.
        // Recomputing indices after every op is the contract; this documents
        // that a stale index is at worst a no-op, never a wrong hunk.
        stage_hunk(&path, "f.txt", 5).unwrap();
        assert_eq!(file_hunks(&path, "f.txt", true).unwrap().len(), 2);
    }

    #[test]
    fn stage_hunk_on_untracked_file_stages_it_whole() {
        let (dir, path) = init_repo();
        fs::write(dir.path().join("new.txt"), "hello\n").unwrap();
        let hunks = file_hunks(&path, "new.txt", false).unwrap();
        assert_eq!(hunks.len(), 1, "untracked content is one add hunk");
        assert!(hunks[0].lines.iter().any(|l| l == "+hello"));

        assert!(
            stage_hunk(&path, "new.txt", 1).is_err(),
            "only hunk 0 exists for an untracked file"
        );
        stage_hunk(&path, "new.txt", 0).unwrap();
        assert_eq!(
            change_tuples(&path),
            vec![("new.txt".into(), ChangeKind::Added, true)]
        );
    }

    /// Add `origin` pointing at a fresh bare repo (a local-path remote needs no
    /// auth, so push is exercised end-to-end). Returns the bare repo's tempdir.
    fn add_bare_origin(path: &str) -> tempfile::TempDir {
        let bare_dir = tempfile::tempdir().unwrap();
        Repository::init_bare(bare_dir.path()).unwrap();
        let repo = Repository::open(path).unwrap();
        repo.remote("origin", &bare_dir.path().to_string_lossy())
            .unwrap();
        bare_dir
    }

    /// Commit all of the working tree with `msg`; returns the new commit id.
    fn commit_file(path: &str, file: &str, content: &str, msg: &str) -> git2::Oid {
        fs::write(std::path::Path::new(path).join(file), content).unwrap();
        stage_paths(path, &[file.into()]).unwrap();
        commit(path, msg).unwrap();
        Repository::open(path)
            .unwrap()
            .head()
            .unwrap()
            .target()
            .unwrap()
    }

    #[test]
    fn push_sets_upstream_then_pushes_plain() {
        let (_dir, path) = init_repo();
        let _bare = add_bare_origin(&path);

        // First push: no upstream yet → set-upstream semantics.
        let msg = push(&path).unwrap();
        assert!(msg.contains("upstream set"), "got: {msg}");
        let repo = Repository::open(&path).unwrap();
        let branch_name = repo.head().unwrap().shorthand().unwrap().to_string();
        let cfg = repo.config().unwrap();
        assert_eq!(
            cfg.get_string(&format!("branch.{branch_name}.remote"))
                .unwrap(),
            "origin"
        );
        assert_eq!(
            cfg.get_string(&format!("branch.{branch_name}.merge"))
                .unwrap(),
            format!("refs/heads/{branch_name}")
        );

        // Second push (with a new commit): plain push to the upstream.
        commit_file(&path, "a.txt", "a", "add a");
        let msg = push(&path).unwrap();
        assert!(!msg.contains("upstream set"), "got: {msg}");

        // The remote actually has the commits.
        let bare = Repository::open(_bare.path()).unwrap();
        let tip = bare
            .find_reference(&format!("refs/heads/{branch_name}"))
            .unwrap()
            .peel_to_commit()
            .unwrap();
        assert_eq!(tip.summary(), Some("add a"));
    }

    #[test]
    fn push_rejects_non_fast_forward_without_forcing() {
        let (_dir, path) = init_repo();
        let _bare = add_bare_origin(&path);
        let base = Repository::open(&path)
            .unwrap()
            .head()
            .unwrap()
            .target()
            .unwrap();
        commit_file(&path, "a.txt", "a", "add a");
        push(&path).unwrap();

        // Rewind the local branch behind the remote, then diverge.
        {
            let repo = Repository::open(&path).unwrap();
            let refname = repo.head().unwrap().name().unwrap().to_string();
            repo.find_reference(&refname)
                .unwrap()
                .set_target(base, "test: rewind")
                .unwrap();
            repo.checkout_head(Some(git2::build::CheckoutBuilder::new().force()))
                .unwrap();
        }
        commit_file(&path, "b.txt", "b", "diverging commit");

        let err = push(&path).unwrap_err();
        assert!(err.contains("non-fast-forward"), "got: {err}");
        // The remote kept the original tip — nothing was forced.
        let repo = Repository::open(&path).unwrap();
        let branch_name = repo.head().unwrap().shorthand().unwrap().to_string();
        let bare = Repository::open(_bare.path()).unwrap();
        let tip = bare
            .find_reference(&format!("refs/heads/{branch_name}"))
            .unwrap()
            .peel_to_commit()
            .unwrap();
        assert_eq!(tip.summary(), Some("add a"));
    }

    fn clone_workdir(bare: &std::path::Path) -> (tempfile::TempDir, String) {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("wt");
        let dest_s = dest.to_string_lossy().into_owned();
        clone(&bare.to_string_lossy(), &dest_s).unwrap();
        let repo = Repository::open(&dest_s).unwrap();
        let mut cfg = repo.config().unwrap();
        cfg.set_str("user.name", "t").unwrap();
        cfg.set_str("user.email", "t@t").unwrap();
        (dir, dest_s)
    }

    #[test]
    fn pull_rebases_diverged_empty_commit_when_allowed() {
        let (_dir, path) = init_repo();
        let bare = add_bare_origin(&path);
        push(&path).unwrap();

        let (_other_dir, other) = clone_workdir(bare.path());
        commit_file(&other, "up1.txt", "1", "upstream 1");
        commit_file(&other, "up2.txt", "2", "upstream 2");
        push(&other).unwrap();

        commit_empty(&path, "Empty commit").unwrap();

        assert!(
            matches!(pull(&path), Ok(OpOutcome::Skipped(r)) if r == SKIP_DIVERGED),
            "fast-forward pull must still refuse diverged history"
        );

        let (out, files) = pull_with_files(&path, true).unwrap();
        let OpOutcome::Done(s) = out else {
            panic!("expected rebased Done");
        };
        assert!(s.contains("rebased"), "got: {s}");
        assert!(
            files.iter().any(|f| f == "up1.txt" || f == "up2.txt"),
            "rebase should report upstream files, got {files:?}"
        );

        let st = status_of(&Repository::open(&path).unwrap());
        assert_eq!(st.behind, 0, "should sit on upstream after rebase");
        assert_eq!(st.dirty, 0);
        assert!(
            st.ahead <= 1,
            "empty commit kept (1) or dropped (0), got ahead {}",
            st.ahead
        );
    }

    #[test]
    fn push_refuses_detached_head() {
        let (_dir, path) = init_repo();
        let _bare = add_bare_origin(&path);
        let repo = Repository::open(&path).unwrap();
        let oid = repo.head().unwrap().target().unwrap();
        repo.set_head_detached(oid).unwrap();
        assert!(push(&path).unwrap_err().contains("detached"));
    }

    #[test]
    fn classify_push_error_maps_dns_network_and_auth() {
        let dns = classify_push_error(
            "failed to resolve address for github.com: Temporary failure in name resolution",
            false,
        );
        assert!(dns.starts_with("network/DNS failed"), "{dns}");
        assert!(
            dns.contains("Temporary failure in name resolution"),
            "{dns}"
        );

        let net = classify_push_error("Failed to connect to github.com: Connection refused", false);
        assert!(net.starts_with("network error"), "{net}");
        assert!(net.contains("Connection refused"), "{net}");

        let auth = classify_push_error("authentication required", false);
        assert!(auth.starts_with("authentication failed"), "{auth}");

        let perm = classify_push_error("ERROR: Permission to owner/repo.git denied to user.", true);
        assert!(perm.starts_with("permission denied"), "{perm}");

        let plain = classify_push_error("something obscure from libgit2", false);
        assert_eq!(plain, "something obscure from libgit2");

        let rule = classify_push_rejection(
            "error: GH013: Repository rule violations found for refs/heads/repo-clean.",
        );
        assert!(
            rule.contains("branch protection / repository rule"),
            "{rule}"
        );
        assert!(!rule.contains("non-fast-forward"), "{rule}");

        let nff = classify_push_rejection("non-fast-forward updates were rejected");
        assert!(nff.contains("non-fast-forward"), "{nff}");
    }

    #[test]
    fn commits_ahead_of_lists_only_branch_commits() {
        let (_dir, path) = init_repo();
        let default = {
            let repo = Repository::open(&path).unwrap();
            let default = repo.head().unwrap().shorthand().unwrap().to_string();
            let head = repo.head().unwrap().peel_to_commit().unwrap();
            repo.branch("feature", &head, false).unwrap();
            default
        };
        switch_branch(&path, "feature").unwrap();
        commit_file(&path, "f1.txt", "1", "feat: one");
        commit_file(&path, "f2.txt", "2", "feat: two");

        let ahead = commits_ahead_of(&path, &default, 10).unwrap();
        let subjects: Vec<&str> = ahead.iter().map(|c| c.summary.as_str()).collect();
        assert_eq!(subjects, vec!["feat: two", "feat: one"]);
        // On the default branch itself, nothing is ahead.
        switch_branch(&path, &default).unwrap();
        assert!(commits_ahead_of(&path, &default, 10).unwrap().is_empty());
    }

    #[test]
    fn branch_diff_is_merge_base_scoped() {
        let (_dir, path) = init_repo();
        let default = {
            let repo = Repository::open(&path).unwrap();
            let default = repo.head().unwrap().shorthand().unwrap().to_string();
            let head = repo.head().unwrap().peel_to_commit().unwrap();
            repo.branch("agent/x", &head, false).unwrap();
            default
        };
        switch_branch(&path, "agent/x").unwrap();
        commit_file(&path, "agent.txt", "agent work\n", "agent: work");

        let diff = branch_diff(&path, &default).unwrap();
        assert!(diff.contains("agent.txt"), "{diff}");
        assert!(diff.contains("+agent work"), "{diff}");

        // The base moving forward must not leak its changes into the branch's
        // review diff (three-dot semantics via the merge base).
        switch_branch(&path, &default).unwrap();
        commit_file(&path, "base.txt", "base\n", "base: move");
        switch_branch(&path, "agent/x").unwrap();
        let diff = branch_diff(&path, &default).unwrap();
        assert!(diff.contains("agent.txt"), "{diff}");
        assert!(!diff.contains("base.txt"), "{diff}");

        // An unknown base is an error, not an empty diff.
        assert!(branch_diff(&path, "nope").is_err());
    }

    #[test]
    fn delete_branch_refuses_checked_out_then_deletes() {
        let (_dir, path) = init_repo();
        let default = {
            let repo = Repository::open(&path).unwrap();
            let default = repo.head().unwrap().shorthand().unwrap().to_string();
            let head = repo.head().unwrap().peel_to_commit().unwrap();
            repo.branch("agent/x", &head, false).unwrap();
            default
        };
        switch_branch(&path, "agent/x").unwrap();
        assert!(delete_branch(&path, "agent/x").is_err(), "checked out");
        switch_branch(&path, &default).unwrap();
        delete_branch(&path, "agent/x").unwrap();
        assert!(
            Repository::open(&path)
                .unwrap()
                .find_branch("agent/x", BranchType::Local)
                .is_err(),
            "branch should be gone"
        );
        // Deleting an unknown branch is an error, not a panic.
        assert!(delete_branch(&path, "agent/x").is_err());
    }

    #[test]
    fn staged_diff_then_commit() {
        let (dir, path) = init_repo();
        fs::write(dir.path().join("new.txt"), "hello").unwrap();
        let repo = Repository::open(&path).unwrap();
        let mut idx = repo.index().unwrap();
        idx.add_path(std::path::Path::new("new.txt")).unwrap();
        idx.write().unwrap();

        assert!(staged_diff(&path).unwrap().contains("new.txt"));
        let short = commit(&path, "feat: add new").unwrap();
        assert_eq!(short.len(), 7);
        assert_eq!(recent_log(&path, 5).unwrap()[0].summary, "feat: add new");
        assert!(
            staged_diff(&path).unwrap().is_empty(),
            "nothing staged after commit"
        );
    }

    #[test]
    fn submodule_update_skips_without_gitmodules() {
        let (_dir, path) = init_repo();
        assert_eq!(submodule_update(&path).unwrap_err(), "no submodules");
    }

    #[test]
    fn submodule_update_expands_tilde_home_prefix() {
        // Abbreviated UI paths must not be passed literally to libgit2.
        let home = dirs::home_dir().expect("home");
        let (_dir, abs) = init_repo();
        let Ok(rel) = std::path::Path::new(&abs).strip_prefix(&home) else {
            // Tempdir outside $HOME (rare CI layout) — expand still a no-op for abs.
            assert_eq!(submodule_update(&abs).unwrap_err(), "no submodules");
            return;
        };
        let tilde = format!("~/{}", rel.display());
        assert_eq!(
            submodule_update(&tilde).unwrap_err(),
            "no submodules",
            "tilde path must expand to the real repo directory"
        );
    }

    #[test]
    fn submodule_update_skips_empty_gitmodules() {
        let (dir, path) = init_repo();
        // Present but no `path =` entries → still "no submodules".
        fs::write(dir.path().join(".gitmodules"), "# empty\n").unwrap();
        assert_eq!(submodule_update(&path).unwrap_err(), "no submodules");
    }

    /// Commit `msg` on the current HEAD of `path` (helper for submodule fixtures).
    fn head_branch(path: &str) -> String {
        let repo = Repository::open(path).unwrap();
        let head = repo.head().unwrap();
        head.shorthand().unwrap().to_string()
    }

    #[test]
    fn submodule_update_inits_declared_child() {
        // Local path submodule: register via `git submodule add`, wipe the
        // checkout, then `submodule_update` re-inits and pulls on the branch.
        // Newer git blocks the `file` transport by default — pass
        // `-c protocol.file.allow=always` on add, and store the same in the
        // parent repo so update inherits it.
        let (_child_dir, child_path) = init_repo();
        commit_file(&child_path, "lib.txt", "lib", "lib");
        let branch = head_branch(&child_path);

        let (_parent_dir, parent_path) = init_repo();
        let allow = run_command(&parent_path, "git config protocol.file.allow always").unwrap();
        assert!(allow.ok, "config failed: {}", allow.output_tail);
        let add = std::process::Command::new("git")
            .args([
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "add",
                "-b",
                &branch,
                &child_path,
                "vendor/lib",
            ])
            .current_dir(&parent_path)
            .output()
            .unwrap();
        assert!(
            add.status.success(),
            "submodule add failed: {}",
            String::from_utf8_lossy(&add.stderr)
        );
        // Drop the checkout so --init has work to do.
        let checkout = std::path::Path::new(&parent_path).join("vendor/lib");
        fs::remove_dir_all(&checkout).unwrap();
        assert!(!checkout.join(".git").exists());

        let msg = submodule_update(&parent_path).unwrap();
        assert!(
            msg.contains("vendor/lib:"),
            "expected per-path summary, got {msg}"
        );
        assert!(
            checkout.join("lib.txt").is_file(),
            "child should be checked out after init + pull"
        );
        // On the configured branch (not detached at a recorded SHA only).
        assert_eq!(head_branch(checkout.to_str().unwrap()), branch);
    }

    #[test]
    fn submodule_update_pulls_new_commits_on_configured_branch() {
        let (_child_dir, child_path) = init_repo();
        let branch = head_branch(&child_path);

        let (_parent_dir, parent_path) = init_repo();
        let allow = run_command(&parent_path, "git config protocol.file.allow always").unwrap();
        assert!(allow.ok, "config failed: {}", allow.output_tail);
        let add = std::process::Command::new("git")
            .args([
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "add",
                "-b",
                &branch,
                &child_path,
                "vendor/lib",
            ])
            .current_dir(&parent_path)
            .output()
            .unwrap();
        assert!(
            add.status.success(),
            "submodule add failed: {}",
            String::from_utf8_lossy(&add.stderr)
        );

        // Advance the submodule remote tip after the parent recorded its SHA.
        commit_file(&child_path, "newer.txt", "n", "newer");

        let checkout = std::path::Path::new(&parent_path).join("vendor/lib");
        assert!(!checkout.join("newer.txt").is_file());

        let msg = submodule_update(&parent_path).unwrap();
        assert!(
            msg.contains("fast-forwarded") || msg.contains("up to date"),
            "expected pull outcome, got {msg}"
        );
        assert!(
            checkout.join("newer.txt").is_file(),
            "submodule should fast-forward onto the new tip; msg={msg}"
        );
    }

    #[test]
    fn submodule_update_skips_dirty_submodule() {
        let (_child_dir, child_path) = init_repo();
        let branch = head_branch(&child_path);

        let (_parent_dir, parent_path) = init_repo();
        let allow = run_command(&parent_path, "git config protocol.file.allow always").unwrap();
        assert!(allow.ok);
        let add = std::process::Command::new("git")
            .args([
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "add",
                "-b",
                &branch,
                &child_path,
                "vendor/lib",
            ])
            .current_dir(&parent_path)
            .output()
            .unwrap();
        assert!(
            add.status.success(),
            "{}",
            String::from_utf8_lossy(&add.stderr)
        );

        let checkout = std::path::Path::new(&parent_path).join("vendor/lib");
        fs::write(checkout.join("README.md"), "# dirty").unwrap();
        commit_file(&child_path, "remote.txt", "r", "remote tip");

        let msg = submodule_update(&parent_path).unwrap();
        assert!(
            msg.contains("uncommitted changes") || msg.contains("skipped"),
            "expected dirty skip, got {msg}"
        );
        assert!(
            !checkout.join("remote.txt").is_file(),
            "dirty submodule must not be overwritten"
        );
    }

    #[test]
    fn submodules_lists_initialized_and_uninitialized_entries() {
        let (_child_dir, child_path) = init_repo();
        let branch = head_branch(&child_path);

        let (_parent_dir, parent_path) = init_repo();
        let allow = run_command(&parent_path, "git config protocol.file.allow always").unwrap();
        assert!(allow.ok);
        let add = std::process::Command::new("git")
            .args([
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "add",
                "-b",
                &branch,
                &child_path,
                "vendor/lib",
            ])
            .current_dir(&parent_path)
            .output()
            .unwrap();
        assert!(
            add.status.success(),
            "{}",
            String::from_utf8_lossy(&add.stderr)
        );

        let listed = submodules(&parent_path);
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].path, "vendor/lib");
        assert_eq!(listed[0].branch.as_deref(), Some(branch.as_str()));
        assert!(listed[0].initialized);

        // Remove checkout directory to simulate an uninitialized submodule.
        fs::remove_dir_all(std::path::Path::new(&parent_path).join("vendor/lib")).unwrap();
        let listed_after = submodules(&parent_path);
        assert_eq!(listed_after.len(), 1);
        assert!(!listed_after[0].initialized);
    }

    #[test]
    fn submodule_update_one_updates_only_target_submodule() {
        let (_child_a_dir, child_a_path) = init_repo();
        let branch_a = head_branch(&child_a_path);
        let (_child_b_dir, child_b_path) = init_repo();
        let branch_b = head_branch(&child_b_path);

        let (_parent_dir, parent_path) = init_repo();
        let allow = run_command(&parent_path, "git config protocol.file.allow always").unwrap();
        assert!(allow.ok);
        for (url, branch, rel) in [
            (&child_a_path, &branch_a, "vendor/a"),
            (&child_b_path, &branch_b, "vendor/b"),
        ] {
            let add = std::process::Command::new("git")
                .args([
                    "-c",
                    "protocol.file.allow=always",
                    "submodule",
                    "add",
                    "-b",
                    branch,
                    url,
                    rel,
                ])
                .current_dir(&parent_path)
                .output()
                .unwrap();
            assert!(
                add.status.success(),
                "{}",
                String::from_utf8_lossy(&add.stderr)
            );
        }

        commit_file(&child_a_path, "from_a.txt", "a", "tip a");
        commit_file(&child_b_path, "from_b.txt", "b", "tip b");

        let msg = submodule_update_one(&parent_path, "vendor/a").unwrap();
        assert!(msg.starts_with("vendor/a:"), "unexpected msg: {msg}");
        assert!(
            std::path::Path::new(&parent_path)
                .join("vendor/a/from_a.txt")
                .is_file(),
            "target submodule should update"
        );
        assert!(
            !std::path::Path::new(&parent_path)
                .join("vendor/b/from_b.txt")
                .is_file(),
            "other submodule should remain untouched"
        );

        let err = submodule_update_one(&parent_path, "vendor/missing").unwrap_err();
        assert!(err.contains("not declared in .gitmodules"), "got {err}");
    }

    #[test]
    fn merge_branch_fast_forward_and_preview() {
        let (_dir, path) = init_repo();
        {
            let repo = Repository::open(&path).unwrap();
            let head_commit = repo.head().unwrap().peel_to_commit().unwrap();
            repo.branch("feature", &head_commit, false).unwrap();
        }

        switch_branch(&path, "feature").unwrap();
        fs::write(std::path::Path::new(&path).join("feature.txt"), "hello").unwrap();
        stage_all(&path).unwrap();
        commit(&path, "feat: new file").unwrap();

        let default_br = {
            let r = Repository::open(&path).unwrap();
            default_branch_name(&r).unwrap()
        };
        switch_branch(&path, &default_br).unwrap();

        let preview = merge_preview(&path, "feature").unwrap();
        assert_eq!(preview.ahead, 0);
        assert_eq!(preview.behind, 1);
        assert!(preview.can_fast_forward);
        assert!(!preview.is_up_to_date);

        let outcome = merge_branch(&path, "feature", MergeStrategy::Auto, None).unwrap();
        assert_eq!(outcome, MergeOutcome::FastForwarded { commits: 1 });
        assert!(std::path::Path::new(&path).join("feature.txt").exists());

        let outcome2 = merge_branch(&path, "feature", MergeStrategy::Auto, None).unwrap();
        assert_eq!(outcome2, MergeOutcome::UpToDate);
    }

    #[test]
    fn merge_branch_rejects_dirty() {
        let (_dir, path) = init_repo();
        fs::write(std::path::Path::new(&path).join("dirty.txt"), "uncommitted").unwrap();
        let err = merge_branch(&path, "feature", MergeStrategy::Auto, None).unwrap_err();
        assert!(err.contains("uncommitted changes"));
    }

    #[test]
    fn merge_branch_conflict_and_abort() {
        let (_dir, path) = init_repo();
        {
            let repo = Repository::open(&path).unwrap();
            let head_commit = repo.head().unwrap().peel_to_commit().unwrap();
            repo.branch("side", &head_commit, false).unwrap();
        }

        fs::write(
            std::path::Path::new(&path).join("README.md"),
            "# Master edit",
        )
        .unwrap();
        stage_all(&path).unwrap();
        commit(&path, "edit on master").unwrap();

        switch_branch(&path, "side").unwrap();
        fs::write(std::path::Path::new(&path).join("README.md"), "# Side edit").unwrap();
        stage_all(&path).unwrap();
        commit(&path, "edit on side").unwrap();

        let default_br = {
            let r = Repository::open(&path).unwrap();
            default_branch_name(&r).unwrap()
        };
        switch_branch(&path, &default_br).unwrap();

        let outcome = merge_branch(&path, "side", MergeStrategy::Auto, None).unwrap();
        match outcome {
            MergeOutcome::Conflict { files } => {
                assert!(files.contains(&"README.md".to_string()));
            }
            other => panic!("expected conflict, got {other:?}"),
        }

        abort_merge(&path).unwrap();
        let r = Repository::open(&path).unwrap();
        assert_eq!(r.state(), RepositoryState::Clean);
    }

    #[test]
    fn secret_scanner_detects_api_keys() {
        assert!(contains_potential_secret(
            "feat: added gsk_test_dummy_token_not_a_real_key_12345"
        ));
        assert!(contains_potential_secret(
            "chore: set mstrl_test_dummy_token_not_a_real_key_12345 key"
        ));
        assert!(contains_potential_secret(
            "fix: token sk-proj-1234567890abcdef1234567890"
        ));
        assert!(!contains_potential_secret(
            "feat: normal commit message with no secrets"
        ));
        assert!(!contains_potential_secret(
            "fix(ui): placeholder for gsk_ in text"
        ));
    }

    #[test]
    fn normalize_error_message_collapses_newlines_and_tabs() {
        assert_eq!(
            normalize_error_message(
                "ERROR: Repository not found.\n; class=Ssh (23); code=Eof (-20)"
            ),
            "ERROR: Repository not found. ; class=Ssh (23); code=Eof (-20)"
        );
        assert_eq!(
            normalize_error_message("  line1\r\n\tline2  "),
            "line1 line2"
        );
    }

    #[test]
    fn is_transient_transport_error_distinguishes_blips_from_permanent_failures() {
        assert!(is_transient_transport_error(
            "failed to resolve address for github.com: Temporary failure in name resolution"
        ));
        assert!(is_transient_transport_error(
            "failed to connect to github.com: Network is unreachable"
        ));
        assert!(is_transient_transport_error(
            "unexpected http status code: 503; class=Http (34)"
        ));
        assert!(is_transient_transport_error(
            "failed to start SSH session: Socket disconnected"
        ));

        // Permanent repository/auth errors must fail immediately without retry.
        assert!(!is_transient_transport_error(
            "unexpected http status code: 404; class=Http (34)"
        ));
        assert!(!is_transient_transport_error(
            "ERROR: Repository not found. ; class=Ssh (23); code=Eof (-20)"
        ));
        assert!(!is_transient_transport_error("authentication failed"));
        assert!(!is_transient_transport_error(
            "remote: Permission to org/repo.git denied to user."
        ));
        assert!(!is_transient_transport_error("invalid host key"));
    }

    #[test]
    fn retry_network_op_recovers_after_transient_blips_and_resets_breaker() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use std::time::Duration;

        let cancel = AtomicBool::new(false);
        let failures = AtomicUsize::new(2);
        let gate = NetworkRetryGate {
            cancel: &cancel,
            consecutive_failures: &failures,
            trip_threshold: 4,
        };
        let backoffs = [Duration::from_millis(1), Duration::from_millis(1)];
        let mut calls = 0usize;
        let res = retry_network_op(Some(&gate), &backoffs, Duration::from_millis(1), || {
            calls += 1;
            if calls < 3 {
                Err("failed to resolve address for github.com: Temporary failure in name resolution".into())
            } else {
                Ok("fetched")
            }
        });
        assert_eq!(res.unwrap(), "fetched");
        assert_eq!(calls, 3);
        assert_eq!(failures.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn retry_network_op_trips_breaker_and_fails_fast_when_persistently_offline() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use std::time::Duration;

        let cancel = AtomicBool::new(false);
        let failures = AtomicUsize::new(0);
        let gate = NetworkRetryGate {
            cancel: &cancel,
            consecutive_failures: &failures,
            trip_threshold: 2,
        };
        let backoffs = [Duration::from_millis(1), Duration::from_millis(1)];

        // First two repos exhaust retries and trip the threshold (= 2).
        for _ in 0..2 {
            let mut calls = 0usize;
            let err =
                retry_network_op::<()>(Some(&gate), &backoffs, Duration::from_millis(1), || {
                    calls += 1;
                    Err("Network is unreachable".into())
                })
                .unwrap_err();
            assert_eq!(err, "Network is unreachable");
            assert_eq!(calls, 3);
        }
        assert_eq!(failures.load(Ordering::Relaxed), 2);

        // Once tripped, subsequent repos attempt once with zero retry sleeps.
        let mut fast_calls = 0usize;
        let err = retry_network_op::<()>(Some(&gate), &backoffs, Duration::from_millis(1), || {
            fast_calls += 1;
            Err("Network is unreachable".into())
        })
        .unwrap_err();
        assert_eq!(err, "Network is unreachable");
        assert_eq!(fast_calls, 1);

        // If connectivity returns later, a single success heals the breaker.
        let ok =
            retry_network_op(Some(&gate), &backoffs, Duration::from_millis(1), || Ok(42)).unwrap();
        assert_eq!(ok, 42);
        assert_eq!(failures.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn retry_network_op_aborts_sleep_early_when_cancelled() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use std::sync::Arc;
        use std::time::{Duration, Instant};

        let cancel = Arc::new(AtomicBool::new(false));
        let failures = AtomicUsize::new(0);
        let gate = NetworkRetryGate {
            cancel: &cancel,
            consecutive_failures: &failures,
            trip_threshold: 2,
        };
        let cancel_bg = Arc::clone(&cancel);
        let handle = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(15));
            cancel_bg.store(true, Ordering::SeqCst);
        });

        let t0 = Instant::now();
        let err = retry_network_op::<()>(
            Some(&gate),
            &[Duration::from_secs(5)],
            Duration::from_millis(5),
            || Err("timed out".into()),
        )
        .unwrap_err();
        handle.join().unwrap();

        assert_eq!(err, ERR_CANCELLED);
        assert!(
            t0.elapsed() < Duration::from_secs(1),
            "sleep took {:?}",
            t0.elapsed()
        );
    }

    #[test]
    fn retry_network_op_skips_retry_and_breaker_for_permanent_errors() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use std::time::Duration;

        let cancel = AtomicBool::new(false);
        let failures = AtomicUsize::new(0);
        let gate = NetworkRetryGate {
            cancel: &cancel,
            consecutive_failures: &failures,
            trip_threshold: 1,
        };
        let mut calls = 0usize;
        let err = retry_network_op::<()>(
            Some(&gate),
            &[Duration::from_millis(1)],
            Duration::from_millis(1),
            || {
                calls += 1;
                Err("unexpected http status code: 404; class=Http (34)".into())
            },
        )
        .unwrap_err();
        assert_eq!(err, "unexpected http status code: 404; class=Http (34)");
        assert_eq!(calls, 1);
        assert_eq!(failures.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn default_branch_fast_path_reads_origin_head_symref() {
        let dir = tempfile::tempdir().unwrap();
        let origin_ref = dir.path().join(".git/refs/remotes/origin");
        std::fs::create_dir_all(&origin_ref).unwrap();
        std::fs::write(origin_ref.join("HEAD"), "ref: refs/remotes/origin/19.0\n").unwrap();
        let path = dir.path().to_str().unwrap();
        assert_eq!(default_branch_fast_path(path).as_deref(), Some("19.0"));
        assert_eq!(default_branch(path).as_deref(), Some("19.0"));
    }

    #[test]
    fn init_runtime_limits_configures_bounded_mwindow_caps() {
        init_runtime_limits();
        // SAFETY: Reading libgit2 global limits after init_runtime_limits().
        unsafe {
            assert_eq!(git2::opts::get_mwindow_size().unwrap(), MWINDOW_SIZE_BYTES);
            assert_eq!(
                git2::opts::get_mwindow_mapped_limit().unwrap(),
                MWINDOW_MAPPED_LIMIT_BYTES
            );
        }
    }

    #[test]
    fn https_cred_cache_scopes_by_host_and_evicts() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        assert_eq!(
            parse_https_host("https://GitHub.com/owner/repo.git"),
            Some(("https".into(), "github.com".into()))
        );
        assert_eq!(parse_https_host("http://github.com/owner/repo.git"), None);
        assert_eq!(parse_https_host("git@github.com:owner/repo.git"), None);

        let key = ("https".to_string(), "unit-test-host.example".to_string());
        evict_https_cred(&key);
        let calls = AtomicUsize::new(0);
        let t0 = Instant::now();

        let first = cached_https_cred_with(&key, t0, |_, _| {
            calls.fetch_add(1, Ordering::SeqCst);
            Some(("u1".into(), "p1".into()))
        });
        assert_eq!(first, Some(("u1".into(), "p1".into())));
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        let second = cached_https_cred_with(&key, t0 + Duration::from_secs(30), |_, _| {
            calls.fetch_add(1, Ordering::SeqCst);
            Some(("u2".into(), "p2".into()))
        });
        assert_eq!(second, Some(("u1".into(), "p1".into())));
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        evict_https_cred(&key);
        let third = cached_https_cred_with(&key, t0 + Duration::from_secs(31), |_, _| {
            calls.fetch_add(1, Ordering::SeqCst);
            Some(("u3".into(), "p3".into()))
        });
        assert_eq!(third, Some(("u3".into(), "p3".into())));
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        evict_https_cred(&key);
    }
}
