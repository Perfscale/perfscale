//! `import:` — compose test/config documents from a shared base.
//!
//! Both `-c config.yaml` and `-f test.yaml` accept a top-level `import` key
//! naming a base document. The base is loaded first (recursively — it may
//! import its own base), then the importing document is deep-merged on top:
//! objects merge key-by-key, everything else (scalars, arrays — including
//! `steps:`) is replaced by the importing side.
//!
//! Three source forms:
//!
//! ```yaml
//! # relative filesystem path (resolved against the importing file's dir)
//! import: ../shared/_base.yaml
//!
//! # raw HTTP(S) URL — ref pinned in the path
//! import: "https://raw.githubusercontent.com/org/repo/v1.2.0/perf/_base.yaml"
//!
//! # any git host (SSH or HTTPS remotes, self-hosted included)
//! import:
//!   git: git@gitlab.example.com:group/repo.git
//!   ref: v1.2.0
//!   file: perf/config/_base.yaml
//! ```
//!
//! # Security
//!
//! Resolution happens at config-load time — *before* the
//! `allow_file_actions`/`allow_process_actions` gates ever run — so a network
//! fetch here is an SSRF primitive and a supply-chain vector (a remote base
//! can carry `allow_process_actions: true` plus a `std/child_process@v1`
//! step). Permission to touch the network therefore comes from the caller,
//! never from the document itself: remote imports are fail-closed until the
//! embedding process sets [`ImportOptions::allow_remote`] (the CLI maps this
//! to `--allow-remote-import`). A document cannot grant itself the right.
//!
//! Origin confinement follows the same logic: a document fetched from a URL
//! or a git repo may only import siblings from its own origin (relative URL,
//! or a path inside the same clone — `../` escapes out of the clone root are
//! rejected). A remote document can never read the local filesystem.
//!
//! # Caching
//!
//! Git clones land under `~/.cache/perfscale/imports/<hash(git+ref)>`
//! (`$XDG_CACHE_HOME` respected, `$PERFSCALE_CACHE_DIR` overrides). Tags and
//! commit SHAs are treated as immutable — cached forever, content-addressed.
//! Branches are mutable: a cached branch is revalidated with `git ls-remote`
//! after a short TTL, so a floating `ref: main` never silently freezes at
//! its first fetch. [`ImportOptions::refresh`] (`--refresh-imports`) forces
//! refetch of every tag/branch ref; SHAs never refetch.
//!
//! Cloning shells out to the system `git` binary (like the `--k6`/`--locust`
//! runners shell out to theirs) — no libgit2/gitoxide dependency, and the
//! user's existing SSH agent, credential helpers, and proxy config all apply.
//!
//! Remote **library** sources (RFC 005 phase 3 — `https://…` and
//! `git+…@ref#path` in `libraries[].use`) share this machinery: at load time
//! they resolve through the `perfscale.lock` sitting next to the declaring
//! document and are rewritten to their content-addressed artifact under
//! `<cache>/libraries/<sha256>.wasm`, so `run`/`lint` stay fully offline.
//! `perfscale install` loads with [`ImportOptions::collect_libraries`]
//! instead, which gathers the declarations without resolving them.

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::library::lockfile;
use crate::library::{is_remote_ref, normalize_sha256};

/// How long a cached *branch* ref is trusted before `git ls-remote`
/// revalidates it. Tags and SHAs never expire.
const BRANCH_TTL_SECS: u64 = 300;

/// Import chains deeper than this are almost certainly a mistake even
/// without a cycle (each hop is a fetch); fail with the chain printed.
const MAX_DEPTH: usize = 16;

/// Refuse to buffer HTTP import bodies beyond this size.
const MAX_HTTP_BODY: usize = 10 * 1024 * 1024;

const REMOTE_BLOCKED: &str = "remote import blocked: this document imports from the network, \
     which is disabled by default (a config from an untrusted source must not be able to \
     reach out or pull in steps that relax the sandbox). Re-run with --allow-remote-import \
     if you trust every import in the chain";

// ---------------------------------------------------------------------------
// Spec (what appears in YAML)
// ---------------------------------------------------------------------------

/// The value of a top-level `import:` key.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum ImportSpec {
    /// A relative filesystem path, or an `http(s)://` URL with the ref
    /// already pinned in the path.
    Path(String),
    /// A file at a ref of an arbitrary git remote (SSH or HTTPS).
    Git(GitImport),
}

/// `import: { git, ref, file }` — fetch `file` from `git` at `ref`.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct GitImport {
    /// Git remote, e.g. `git@gitlab.example.com:group/repo.git` or
    /// `https://github.com/org/repo.git`.
    pub git: String,
    /// Tag, branch, or commit SHA. Tags/SHAs cache forever; branches
    /// revalidate against the remote after a short TTL.
    #[serde(rename = "ref")]
    pub git_ref: String,
    /// Path of the YAML document inside the repository.
    pub file: String,
}

/// A hook the embedding process can install to veto each network target
/// before it is contacted. Called with the raw remote string — an
/// `http(s)://` URL or a git remote — for every hop of the import chain,
/// including hops discovered inside already-fetched documents. A server
/// resolving imports on behalf of users (SSRF exposure) uses this to reject
/// loopback/private hosts; the CLI leaves it unset.
pub type RemoteGuard = dyn Fn(&str) -> Result<(), String> + Send + Sync;

/// A library declaration collected while loading a document — install mode
/// ([`ImportOptions::collect_libraries`]) gathers these instead of resolving
/// them, so the caller (`perfscale install`) can fetch, verify, and pin each
/// remote one and precompile (burn) every WASM one, local paths included.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CollectedLibrary {
    /// Directory the declaring document's `perfscale.lock` belongs to: the
    /// document's own directory, or the repository root for a document
    /// loaded out of a git clone.
    pub declaring_dir: PathBuf,
    /// The `use:` string — the lockfile key for remote refs; an absolute
    /// path (anchored to the declaring document) for local `.wasm` refs.
    pub use_: String,
    /// The declared `sha256:` field, if any (optional — for HTTPS the
    /// lockfile pin fills in when it is absent, see `perfscale install`).
    pub sha256: Option<String>,
}

/// A WASM reporter declaration collected while loading a document — install
/// mode ([`ImportOptions::collect_reporters`]) gathers these so the caller
/// (`perfscale install`) can prewarm the reporters burn cache.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CollectedReporter {
    /// The module path from `use: wasm:<path>`, already anchored to the
    /// declaring document's directory.
    pub module: String,
}

/// Caller-side policy for import resolution. Fail-closed by construction:
/// `Default` allows local file imports only.
#[derive(Clone)]
pub struct ImportOptions {
    /// Permit `http(s)://` and `git:` imports. Set by the *caller* (CLI flag
    /// `--allow-remote-import`), never parsed from the document.
    pub allow_remote: bool,
    /// Force refetch of tag/branch git imports (SHAs are immutable and never
    /// refetch). CLI flag `--refresh-imports`.
    pub refresh: bool,
    /// Cache directory override; defaults to
    /// `$PERFSCALE_CACHE_DIR` → `$XDG_CACHE_HOME/perfscale` → `~/.cache/perfscale`.
    pub cache_dir: Option<PathBuf>,
    /// Per-target veto for remote fetches; see [`RemoteGuard`].
    pub remote_guard: Option<std::sync::Arc<RemoteGuard>>,
    /// Resolve remote (`https://` / `git+`) `libraries[].use` refs through
    /// `perfscale.lock` + the artifact cache at load time (default: true).
    /// `perfscale install` turns this off and collects instead.
    pub resolve_libraries: bool,
    /// Install mode: collect remote library declarations per document
    /// instead of resolving them. Takes precedence over
    /// `resolve_libraries`.
    pub collect_libraries: Option<std::sync::Arc<std::sync::Mutex<Vec<CollectedLibrary>>>>,
    /// Install mode: collect `wasm:` reporter declarations per document so
    /// `perfscale install` can prewarm their burn cache.
    pub collect_reporters: Option<std::sync::Arc<std::sync::Mutex<Vec<CollectedReporter>>>>,
}

impl Default for ImportOptions {
    fn default() -> Self {
        Self {
            allow_remote: false,
            refresh: false,
            cache_dir: None,
            remote_guard: None,
            resolve_libraries: true,
            collect_libraries: None,
            collect_reporters: None,
        }
    }
}

impl std::fmt::Debug for ImportOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ImportOptions")
            .field("allow_remote", &self.allow_remote)
            .field("refresh", &self.refresh)
            .field("cache_dir", &self.cache_dir)
            .field("remote_guard", &self.remote_guard.as_ref().map(|_| "<fn>"))
            .field("resolve_libraries", &self.resolve_libraries)
            .field("collect_libraries", &self.collect_libraries.is_some())
            .field("collect_reporters", &self.collect_reporters.is_some())
            .finish()
    }
}

impl ImportOptions {
    fn check_remote(&self, target: &str) -> Result<(), String> {
        match &self.remote_guard {
            Some(guard) => guard(target),
            None => Ok(()),
        }
    }
}

// ---------------------------------------------------------------------------
// Public entry points
// ---------------------------------------------------------------------------

/// Load a local YAML document, resolve its `import` chain, and return the
/// merged JSON value plus the number of imports resolved (0 = plain file).
pub async fn load_document(path: &Path, opts: &ImportOptions) -> Result<(Value, usize), String> {
    let text = crate::rt::fs::read_to_string(path)
        .await
        .map_err(|e| format!("failed to read '{}': {e}", path.display()))?;
    let dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    let fp = fingerprint_local(path);
    let mut chain = vec![fp];
    let mut resolved = 0usize;
    let value = resolve_text(
        &text,
        Origin::Local { dir },
        opts,
        &mut chain,
        &mut resolved,
    )
    .await?;
    Ok((value, resolved))
}

/// [`load_document`] + schema validation into a [`crate::yaml::ConfigFile`].
pub async fn load_config_file(
    path: &Path,
    opts: &ImportOptions,
) -> Result<crate::yaml::ConfigFile, String> {
    let (value, _) = load_document(path, opts).await?;
    crate::yaml::config_from_value(value)
}

/// [`load_document`] + schema validation into a [`crate::step::TestDef`].
/// Resolve the `import` chain of an already-parsed document that has no
/// local filesystem origin — one submitted over an API rather than read from
/// disk. Relative-path imports are rejected at the top level (there is no
/// directory to resolve them against); URL and git imports follow the same
/// [`ImportOptions`] policy as file-based loading. Returns the merged value
/// plus the number of imports resolved (0 = the document had no `import`).
pub async fn resolve_value(value: Value, opts: &ImportOptions) -> Result<(Value, usize), String> {
    let mut chain = vec!["<inline document>".to_string()];
    let mut resolved = 0usize;
    let merged = resolve_parsed(value, Origin::Detached, opts, &mut chain, &mut resolved).await?;
    Ok((merged, resolved))
}

pub async fn load_test_file(
    path: &Path,
    opts: &ImportOptions,
) -> Result<crate::step::TestDef, String> {
    let (value, _) = load_document(path, opts).await?;
    crate::yaml::test_from_value(value)
}

// ---------------------------------------------------------------------------
// Resolution
// ---------------------------------------------------------------------------

/// Where the document currently being resolved came from — determines how a
/// relative `import:` inside it is interpreted, and what it may reach.
enum Origin {
    /// No filesystem origin (submitted over an API): relative imports are
    /// rejected — there is no directory to resolve them against.
    Detached,
    /// Local file: relative imports resolve against its directory.
    Local { dir: PathBuf },
    /// Fetched from a URL: relative imports resolve against that URL.
    Url { base: reqwest::Url },
    /// Checked out of a git clone: relative imports stay inside the clone.
    Git {
        git: String,
        git_ref: String,
        repo_root: PathBuf,
        /// Directory of the current file, absolute, inside `repo_root`.
        dir: PathBuf,
    },
}

async fn resolve_text(
    text: &str,
    origin: Origin,
    opts: &ImportOptions,
    chain: &mut Vec<String>,
    resolved: &mut usize,
) -> Result<Value, String> {
    let value: Value = serde_yaml::from_str(text).map_err(|e| format!("invalid YAML: {e}"))?;
    resolve_parsed(value, origin, opts, chain, resolved).await
}

async fn resolve_parsed(
    mut value: Value,
    origin: Origin,
    opts: &ImportOptions,
    chain: &mut Vec<String>,
    resolved: &mut usize,
) -> Result<Value, String> {
    // Anchor relative `libraries[].use` paths (RFC 005 phase 2) to this
    // document's directory — the same rule `import:` applies to its own
    // relative paths. Per document, *before* merging, so an imported base's
    // library paths stay relative to the base, not the importing file.
    // Remote refs (phase 3) are then resolved through perfscale.lock + the
    // artifact cache — or collected, in install mode.
    match &origin {
        Origin::Local { dir } => {
            anchor_library_paths(&mut value, dir);
            anchor_reporter_paths(&mut value, dir);
            collect_reporters(&value, opts);
            process_remote_libraries(&mut value, dir, opts)?;
        }
        Origin::Git { repo_root, dir, .. } => {
            anchor_library_paths(&mut value, dir);
            anchor_reporter_paths(&mut value, dir);
            collect_reporters(&value, opts);
            // The lockfile of a git-imported document lives at the root of
            // the clone — that is "next to the declaring file" from the
            // repository's point of view, and `perfscale install` writes it
            // there.
            process_remote_libraries(&mut value, repo_root, opts)?;
        }
        // URL/detached documents have no local filesystem to anchor to; a
        // relative `.wasm` path there fails validation with a clear error,
        // and a remote ref fails library validation (no directory to pin a
        // lockfile in).
        Origin::Url { .. } | Origin::Detached => {}
    }

    let Some(import_value) = value.as_object_mut().and_then(|obj| obj.remove("import")) else {
        return Ok(value);
    };

    if chain.len() > MAX_DEPTH {
        return Err(format!(
            "import chain deeper than {MAX_DEPTH} levels:\n  {}",
            chain.join("\n  → ")
        ));
    }

    let spec: ImportSpec = serde_json::from_value(import_value).map_err(|_| {
        "invalid `import`: expected a path/URL string or `{ git, ref, file }`".to_string()
    })?;

    let (base_text, base_origin, fp) = fetch(&spec, &origin, opts).await?;
    if chain.contains(&fp) {
        return Err(format!(
            "import cycle detected:\n  {}\n  → {fp} (already in the chain)",
            chain.join("\n  → ")
        ));
    }

    chain.push(fp);
    *resolved += 1;
    let base = Box::pin(resolve_text(&base_text, base_origin, opts, chain, resolved))
        .await
        .map_err(|e| format!("in import '{}': {e}", chain.last().unwrap()))?;
    chain.pop();

    Ok(deep_merge(base, value))
}

/// Phase-3 library handling for one document, after path anchoring. In
/// collect mode (install) declarations are recorded and left as-is — remote
/// refs for fetch+pin, local `.wasm` paths (already anchored to the
/// declaring directory) for burn-cache precompilation; otherwise each remote
/// `use:` is rewritten to its pinned artifact in the local cache, so
/// downstream validation only ever sees a local path. Any missing pin or
/// cache entry is a hard error pointing at `perfscale install` — `run`/`lint`
/// never touch the network here.
fn process_remote_libraries(
    value: &mut Value,
    declaring_dir: &Path,
    opts: &ImportOptions,
) -> Result<(), String> {
    let Some(libs) = value.get_mut("libraries").and_then(Value::as_array_mut) else {
        return Ok(());
    };

    if let Some(collect) = &opts.collect_libraries {
        let mut out = collect
            .lock()
            .map_err(|_| "library collection poisoned".to_string())?;
        for entry in libs.iter() {
            let Some(use_) = entry.get("use").and_then(Value::as_str) else {
                continue;
            };
            // Built-ins are native — nothing to fetch or burn.
            if use_.starts_with('@') {
                continue;
            }
            out.push(CollectedLibrary {
                declaring_dir: declaring_dir.to_path_buf(),
                use_: use_.to_string(),
                sha256: entry
                    .get("sha256")
                    .and_then(Value::as_str)
                    .map(str::to_string),
            });
        }
        return Ok(());
    }

    let has_remote = libs.iter().any(|e| {
        e.get("use")
            .and_then(Value::as_str)
            .is_some_and(is_remote_ref)
    });
    if !has_remote {
        return Ok(());
    }
    if !opts.resolve_libraries {
        return Ok(());
    }

    // HTTPS sources may declare their digest; when they do not, the
    // lockfile pin (written by `perfscale install` from the computed
    // digest) is the truth.
    let mut lock: Option<lockfile::Lockfile> = None;
    for entry in libs.iter_mut() {
        let use_ = match entry.get("use").and_then(Value::as_str) {
            Some(s) if is_remote_ref(s) => s.to_string(),
            _ => continue,
        };
        if lock.is_none() {
            lock = Some(lockfile::Lockfile::load(declaring_dir)?.ok_or_else(|| {
                format!(
                    "library '{use_}': no {} found next to '{}' — run `perfscale install`",
                    lockfile::LOCKFILE_NAME,
                    declaring_dir.display()
                )
            })?);
        }
        let lock = lock.as_ref().expect("populated above");
        let Some(pin) = lock.find(&use_) else {
            return Err(format!(
                "library '{use_}': no entry in {} — run `perfscale install`",
                lockfile::lockfile_path(declaring_dir).display()
            ));
        };
        let pin_sha = pin.sha256.clone();
        if use_.starts_with("http://") || use_.starts_with("https://") {
            match entry.get("sha256").and_then(Value::as_str) {
                Some(declared) => {
                    let declared = normalize_sha256(&use_, declared)?;
                    if declared != pin_sha {
                        return Err(format!(
                            "library '{use_}': sha256 mismatch — the YAML declares {declared} but \
                             {} pins {}. A re-published artifact is never swapped in silently; \
                             verify the publisher, then update the YAML and re-run `perfscale install`",
                            lockfile::LOCKFILE_NAME,
                            pin_sha
                        ));
                    }
                    // Normalize the declared digest in place so validation and the
                    // lock always compare lowercase.
                    if let Some(obj) = entry.as_object_mut() {
                        obj.insert("sha256".to_string(), Value::String(declared));
                    }
                }
                // Unpinned https: the lock pin is the digest (install computed
                // it) — surface it in the resolved document.
                None => {
                    if let Some(obj) = entry.as_object_mut() {
                        obj.insert("sha256".to_string(), Value::String(pin_sha.clone()));
                    }
                }
            }
        }
        let cache_path = library_artifact_path(&library_cache_root(opts), &pin_sha);
        if !cache_path.is_file() {
            return Err(format!(
                "library '{use_}': artifact not in cache ({}) — run `perfscale install`",
                cache_path.display()
            ));
        }
        // The cache is content-addressed but the filename is not proof of
        // content: an attacker (or corruption) with write access to the cache
        // dir could replace the bytes under `<sha256>.wasm`. Re-hash at
        // resolution — cheap against compile time — so a swapped artifact is
        // a hard error, never silently run.
        let bytes = std::fs::read(&cache_path)
            .map_err(|e| format!("library '{use_}': failed to read the cached artifact: {e}"))?;
        let actual = sha_hex(&bytes);
        if actual != pin_sha {
            return Err(format!(
                "library '{use_}': the cached artifact {} hashes to {actual}, not the pinned {pin_sha} — the cache is corrupted or tampered with; delete it and re-run `perfscale install`",
                cache_path.display()
            ));
        }
        if let Some(obj) = entry.as_object_mut() {
            obj.insert(
                "use".to_string(),
                Value::String(cache_path.to_string_lossy().into_owned()),
            );
        }
    }
    Ok(())
}

/// The content-addressed library artifact cache: `<cache>/libraries`, under
/// the same root as the `import:` clone cache (`$PERFSCALE_CACHE_DIR` →
/// `$XDG_CACHE_HOME/perfscale` → `~/.cache/perfscale`).
pub fn library_cache_root(opts: &ImportOptions) -> PathBuf {
    opts.cache_dir
        .clone()
        .unwrap_or_else(default_cache_dir)
        .join("libraries")
}

/// Path of one cached artifact: `<cache>/libraries/<sha256>.wasm`.
pub fn library_artifact_path(cache_root: &Path, sha256: &str) -> PathBuf {
    cache_root.join(format!("{sha256}.wasm"))
}

/// Path of one precompiled burn artifact: `<cache>/libraries/<sha256>.cwasm`
/// (RFC 005 burn — see `library::burn`).
pub fn library_burn_path(cache_root: &Path, sha256: &str) -> PathBuf {
    cache_root.join(format!("{sha256}.cwasm"))
}

/// The library cache root when no `ImportOptions` override exists — used by
/// the library loader's burn-cache probe, which runs far from CLI option
/// plumbing. Reads the environment at call time.
#[cfg(feature = "wasm-libs")]
pub fn default_library_cache_root() -> PathBuf {
    default_cache_dir().join("libraries")
}

/// The reporter burn-cache root (`<cache>/reporters`), sibling of the
/// library artifact cache — used by the WASM reporter host's write-through
/// burn cache (see `report::wasm`). Reads the environment at call time.
#[cfg(feature = "wasm-libs")]
pub fn default_reporter_cache_root() -> PathBuf {
    default_cache_dir().join("reporters")
}

/// The reporter burn-cache root with an `ImportOptions` override — used by
/// `perfscale install`, which honors `--cache-dir`-style plumbing.
pub fn reporter_cache_root(opts: &ImportOptions) -> PathBuf {
    opts.cache_dir
        .clone()
        .unwrap_or_else(default_cache_dir)
        .join("reporters")
}

/// Path of one precompiled reporter burn artifact:
/// `<cache>/reporters/<sha256>.cwasm` (same `PFSBURN1` format as libraries).
#[cfg(feature = "wasm-libs")]
pub fn reporter_burn_path(cache_root: &Path, sha256: &str) -> PathBuf {
    cache_root.join(format!("{sha256}.cwasm"))
}

/// Write a reporter burn artifact into the cache, atomically. Same rules as
/// [`write_library_burn`]: the artifact is tied to the producing engine, so
/// an existing file is replaced unconditionally.
#[cfg(feature = "wasm-libs")]
pub fn write_reporter_burn(
    cache_root: &Path,
    sha256: &str,
    bytes: &[u8],
) -> Result<PathBuf, String> {
    write_cache_file(cache_root, &format!("{sha256}.cwasm"), bytes, true)
}

/// Write an artifact into the cache, atomically (temp sibling + rename) so a
/// concurrent run never sees a partial file. Content-addressed: an existing
/// file under the same digest is by definition the same bytes.
pub fn write_library_artifact(
    cache_root: &Path,
    sha256: &str,
    bytes: &[u8],
) -> Result<PathBuf, String> {
    write_cache_file(cache_root, &format!("{sha256}.wasm"), bytes, false)
}

/// Write a burn artifact into the cache, atomically. Unlike the `.wasm`
/// artifact, a `.cwasm` is tied to the engine that produced it, not just to
/// the content digest — an existing file may be a stale artifact from an
/// older perfscale, so this replaces unconditionally (the temp+rename keeps
/// the swap atomic).
pub fn write_library_burn(
    cache_root: &Path,
    sha256: &str,
    bytes: &[u8],
) -> Result<PathBuf, String> {
    write_cache_file(cache_root, &format!("{sha256}.cwasm"), bytes, true)
}

fn write_cache_file(
    cache_root: &Path,
    name: &str,
    bytes: &[u8],
    replace: bool,
) -> Result<PathBuf, String> {
    std::fs::create_dir_all(cache_root)
        .map_err(|e| format!("cache dir '{}': {e}", cache_root.display()))?;
    let dest = cache_root.join(name);
    if !replace && dest.is_file() {
        return Ok(dest);
    }
    let tmp = cache_root.join(format!(".{name}.tmp-{}", std::process::id()));
    std::fs::write(&tmp, bytes).map_err(|e| format!("cache write '{}': {e}", tmp.display()))?;
    match std::fs::rename(&tmp, &dest) {
        Ok(()) => {}
        Err(_) if dest.is_file() => {
            // Lost a race with a concurrent install of the same digest.
            let _ = std::fs::remove_file(&tmp);
        }
        Err(e) => {
            let _ = std::fs::remove_file(&tmp);
            return Err(format!("cache move '{}': {e}", dest.display()));
        }
    }
    Ok(dest)
}

/// Rewrite relative `libraries[].use` paths to be anchored at `dir` (the
/// declaring file's directory). Built-in refs (`@std/...`) and remote sources
/// (`https://`, `git+`) pass through untouched.
fn anchor_library_paths(value: &mut Value, dir: &Path) {
    let Some(libs) = value.get_mut("libraries").and_then(Value::as_array_mut) else {
        return;
    };
    for entry in libs.iter_mut() {
        let Some(use_val) = entry.get_mut("use") else {
            continue;
        };
        let Some(s) = use_val.as_str() else {
            continue;
        };
        if s.starts_with('@') || s.contains("://") || s.starts_with("git+") {
            continue;
        }
        let path = Path::new(s);
        if !path.is_absolute() {
            *use_val = Value::String(dir.join(path).to_string_lossy().into_owned());
        }
    }
}

/// Rewrite relative `wasm:` reporter module paths (`report.reporters[].use`,
/// issue #9) to be anchored at `dir` — the same rule as
/// [`anchor_library_paths`]. Built-in reporters pass through untouched.
fn anchor_reporter_paths(value: &mut Value, dir: &Path) {
    let Some(reporters) = value
        .get_mut("report")
        .and_then(|r| r.get_mut("reporters"))
        .and_then(Value::as_array_mut)
    else {
        return;
    };
    for entry in reporters.iter_mut() {
        let Some(use_val) = entry.get_mut("use") else {
            continue;
        };
        let Some(s) = use_val.as_str() else {
            continue;
        };
        let Some(module) = s.strip_prefix("wasm:") else {
            continue;
        };
        let path = Path::new(module);
        if !path.is_absolute() {
            *use_val = Value::String(format!("wasm:{}", dir.join(path).to_string_lossy()));
        }
    }
}

/// Install mode: gather `report.reporters[].use: wasm:<path>` declarations
/// (already anchored to the declaring document, see [`anchor_reporter_paths`])
/// so `perfscale install` can prewarm their burn cache.
fn collect_reporters(value: &Value, opts: &ImportOptions) {
    let Some(collect) = &opts.collect_reporters else {
        return;
    };
    let Some(reporters) = value
        .get("report")
        .and_then(|r| r.get("reporters"))
        .and_then(Value::as_array)
    else {
        return;
    };
    for entry in reporters {
        let Some(use_) = entry.get("use").and_then(Value::as_str) else {
            continue;
        };
        let Some(module) = use_.strip_prefix("wasm:") else {
            continue;
        };
        if module.is_empty() {
            continue;
        }
        if let Ok(mut out) = collect.lock() {
            out.push(CollectedReporter {
                module: module.to_string(),
            });
        }
    }
}

/// Deep-merge `overlay` on top of `base`: objects merge key-by-key
/// (recursively), any other pair — scalars, arrays, mismatched types — is
/// won by the overlay. This makes `variables:` from a base composable while
/// a local `steps:` list replaces the base's outright. `libraries:` is the
/// one array that concatenates instead (RFC 005): the importing file adds
/// bindings on top of the base's, and a duplicate alias fails validation
/// later (see [`crate::library::validate_libraries`]).
fn deep_merge(base: Value, overlay: Value) -> Value {
    match (base, overlay) {
        (Value::Object(mut base_map), Value::Object(overlay_map)) => {
            for (key, overlay_val) in overlay_map {
                let merged = match base_map.remove(&key) {
                    Some(Value::Array(mut base_items))
                        if key == "libraries" && overlay_val.is_array() =>
                    {
                        base_items.extend(overlay_val.as_array().unwrap().iter().cloned());
                        Value::Array(base_items)
                    }
                    Some(base_val) => deep_merge(base_val, overlay_val),
                    None => overlay_val,
                };
                base_map.insert(key, merged);
            }
            Value::Object(base_map)
        }
        (_, overlay) => overlay,
    }
}

/// Fetch the imported document's text; returns (text, its origin, fingerprint).
async fn fetch(
    spec: &ImportSpec,
    parent: &Origin,
    opts: &ImportOptions,
) -> Result<(String, Origin, String), String> {
    match spec {
        ImportSpec::Path(s) if s.starts_with("http://") || s.starts_with("https://") => {
            if !opts.allow_remote {
                return Err(REMOTE_BLOCKED.into());
            }
            let url =
                reqwest::Url::parse(s).map_err(|e| format!("invalid import URL '{s}': {e}"))?;
            fetch_url(url, opts).await
        }
        ImportSpec::Path(s) if s.starts_with("file://") => Err(format!(
            "import '{s}': file:// URLs are not supported — use a plain relative path"
        )),
        ImportSpec::Path(s) => match parent {
            // No filesystem origin to resolve against: an API-submitted
            // document may import URLs or git refs, never local paths.
            Origin::Detached => Err(format!(
                "import '{s}': relative-path imports are not available for a document \
                 submitted without a file origin — use an http(s):// URL or {{ git, ref, file }}"
            )),
            Origin::Local { dir } => {
                let path = dir.join(s);
                let canonical = path.canonicalize().map_err(|e| {
                    format!("import '{s}': cannot resolve '{}': {e}", path.display())
                })?;
                let text = crate::rt::fs::read_to_string(&canonical)
                    .await
                    .map_err(|e| format!("import '{s}': {e}"))?;
                let dir = canonical
                    .parent()
                    .map(Path::to_path_buf)
                    .unwrap_or_else(|| PathBuf::from("."));
                let fp = canonical.display().to_string();
                Ok((text, Origin::Local { dir }, fp))
            }
            // A URL-origin document imports relative to its own URL — it
            // stays remote; it can never point back into the local FS.
            Origin::Url { base } => {
                let url = base
                    .join(s)
                    .map_err(|e| format!("import '{s}' relative to '{base}': {e}"))?;
                fetch_url(url, opts).await
            }
            // A git-origin document may only import inside its own clone.
            Origin::Git {
                git,
                git_ref,
                repo_root,
                dir,
            } => {
                if s.starts_with('/') {
                    return Err(format!(
                        "import '{s}': a document imported from git cannot use absolute paths"
                    ));
                }
                let path = dir.join(s);
                read_repo_file(repo_root, &path, git, git_ref).await
            }
        },
        ImportSpec::Git(remote) => {
            if !opts.allow_remote {
                return Err(REMOTE_BLOCKED.into());
            }
            opts.check_remote(&remote.git)?;
            let repo_root = git_fetch(remote, opts).await?;
            let path = repo_root.join(&remote.file);
            read_repo_file(&repo_root, &path, &remote.git, &remote.git_ref).await
        }
    }
}

/// Read a file that must live inside `repo_root` (escapes via `../` or
/// symlinks are rejected), returning it with a git origin + fingerprint.
async fn read_repo_file(
    repo_root: &Path,
    path: &Path,
    git: &str,
    git_ref: &str,
) -> Result<(String, Origin, String), String> {
    let root = repo_root
        .canonicalize()
        .map_err(|e| format!("git cache dir '{}' vanished: {e}", repo_root.display()))?;
    let canonical = path.canonicalize().map_err(|e| {
        format!(
            "import: '{}' not found at {git}@{git_ref}: {e}",
            path.display()
        )
    })?;
    if !canonical.starts_with(&root) {
        return Err(format!(
            "import '{}': path escapes the repository root — imports from a git \
             source must stay inside that repository",
            path.display()
        ));
    }
    let text = crate::rt::fs::read_to_string(&canonical)
        .await
        .map_err(|e| format!("import '{}': {e}", canonical.display()))?;
    let rel = canonical
        .strip_prefix(&root)
        .expect("starts_with checked above")
        .to_path_buf();
    let dir = canonical
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| root.clone());
    let fp = format!("{git}#{git_ref}:{}", rel.display());
    Ok((
        text,
        Origin::Git {
            git: git.to_string(),
            git_ref: git_ref.to_string(),
            repo_root: root,
            dir,
        },
        fp,
    ))
}

fn fingerprint_local(path: &Path) -> String {
    path.canonicalize()
        .unwrap_or_else(|_| path.to_path_buf())
        .display()
        .to_string()
}

/// Lowercase hex sha256 — the artifact cache key form.
fn sha_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Read a raw artifact (bytes, not YAML) out of a git checkout — the
/// `#path` of a git library ref at install time. Same confinement as
/// [`read_repo_file`]: `../` and symlink escapes out of `repo_root` are
/// rejected.
pub async fn read_repo_artifact(repo_root: &Path, rel: &str) -> Result<Vec<u8>, String> {
    let root = repo_root
        .canonicalize()
        .map_err(|e| format!("git cache dir '{}' vanished: {e}", repo_root.display()))?;
    let path = root.join(rel);
    let canonical = path
        .canonicalize()
        .map_err(|e| format!("artifact '{rel}' not found in the repository: {e}"))?;
    if !canonical.starts_with(&root) {
        return Err(format!(
            "artifact '{rel}' escapes the repository root — git library paths must stay \
             inside the repository"
        ));
    }
    crate::rt::fs::read(&canonical)
        .await
        .map_err(|e| format!("failed to read artifact '{}': {e}", canonical.display()))
}

// ---------------------------------------------------------------------------
// HTTP
// ---------------------------------------------------------------------------

async fn fetch_url(
    url: reqwest::Url,
    opts: &ImportOptions,
) -> Result<(String, Origin, String), String> {
    let fp = url.as_str().to_string();
    opts.check_remote(url.as_str())?;
    #[cfg(target_arch = "wasm32")]
    let builder = reqwest::Client::builder();
    #[cfg(not(target_arch = "wasm32"))]
    let mut builder = reqwest::Client::builder().timeout(std::time::Duration::from_secs(30));
    // A redirect can hop to a host the guard never saw (the classic SSRF
    // bypass), so when a guard is installed every redirect target passes
    // through it too. (wasm32: fetch follows redirects itself — the final
    // URL is checked after the response instead, see below.)
    #[cfg(not(target_arch = "wasm32"))]
    if let Some(guard) = opts.remote_guard.clone() {
        builder = builder.redirect(reqwest::redirect::Policy::custom(move |attempt| {
            if attempt.previous().len() > 10 {
                return attempt.error("too many redirects");
            }
            match guard(attempt.url().as_str()) {
                Ok(()) => attempt.follow(),
                Err(e) => attempt.error(e),
            }
        }));
    }
    let client = builder
        .build()
        .map_err(|e| format!("import '{fp}': http client: {e}"))?;
    let resp = client
        .get(url.clone())
        .send()
        .await
        .map_err(|e| format!("import '{fp}': request failed: {e}"))?;
    let status = resp.status();
    if !status.is_success() {
        return Err(format!("import '{fp}': HTTP {status}"));
    }
    #[cfg(target_arch = "wasm32")]
    if let Some(guard) = opts.remote_guard.as_ref() {
        guard(resp.url().as_str()).map_err(|e| format!("import '{fp}': redirect target: {e}"))?;
    }
    let body = resp
        .bytes()
        .await
        .map_err(|e| format!("import '{fp}': read failed: {e}"))?;
    if body.len() > MAX_HTTP_BODY {
        return Err(format!(
            "import '{fp}': body exceeds {} bytes",
            MAX_HTTP_BODY
        ));
    }
    let text = String::from_utf8(body.to_vec())
        .map_err(|_| format!("import '{fp}': body is not valid UTF-8"))?;
    Ok((text, Origin::Url { base: url }, fp))
}

// ---------------------------------------------------------------------------
// Git
// ---------------------------------------------------------------------------

#[derive(Debug, Serialize, Deserialize)]
struct CacheMeta {
    /// "sha" | "tag" | "branch"
    kind: String,
    /// Resolved commit SHA of the cached checkout.
    sha: String,
    /// Unix seconds of the last fetch/revalidation.
    fetched_at: u64,
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn default_cache_dir() -> PathBuf {
    if let Ok(dir) = std::env::var("PERFSCALE_CACHE_DIR") {
        return PathBuf::from(dir);
    }
    if let Ok(xdg) = std::env::var("XDG_CACHE_HOME") {
        if !xdg.is_empty() {
            return PathBuf::from(xdg).join("perfscale");
        }
    }
    let home = std::env::var("HOME")
        .or_else(|_| std::env::var("USERPROFILE"))
        .unwrap_or_else(|_| ".".into());
    PathBuf::from(home).join(".cache").join("perfscale")
}

fn cache_entry_dir(opts: &ImportOptions, remote: &GitImport) -> PathBuf {
    let root = opts
        .cache_dir
        .clone()
        .unwrap_or_else(default_cache_dir)
        .join("imports");
    let mut hasher = Sha256::new();
    hasher.update(remote.git.as_bytes());
    hasher.update(b"\n");
    hasher.update(remote.git_ref.as_bytes());
    let digest = hasher.finalize();
    let hex: String = digest.iter().take(8).map(|b| format!("{b:02x}")).collect();
    root.join(hex)
}

fn looks_like_sha(git_ref: &str) -> bool {
    git_ref.len() >= 7
        && git_ref.len() <= 40
        && git_ref.chars().all(|c| c.is_ascii_hexdigit())
        // All-digit strings are more likely a tag like "20260811".
        && git_ref.chars().any(|c| c.is_ascii_alphabetic())
        || git_ref.len() == 40 && git_ref.chars().all(|c| c.is_ascii_hexdigit())
}

/// Run `git <args>` — native only.
#[cfg(target_arch = "wasm32")]
async fn git(_args: &[&str], _cwd: Option<&Path>) -> Result<String, String> {
    Err("git imports are not available in the wasm build (the host has no git/subprocesses) — use a local or https import".into())
}

/// Run `git <args>`, returning trimmed stdout; errors carry trimmed stderr.
#[cfg(not(target_arch = "wasm32"))]
async fn git(args: &[&str], cwd: Option<&Path>) -> Result<String, String> {
    let mut cmd = tokio::process::Command::new("git");
    cmd.args(args)
        .env("GIT_TERMINAL_PROMPT", "0") // fail instead of prompting for creds
        .stdin(std::process::Stdio::null());
    if let Some(dir) = cwd {
        cmd.current_dir(dir);
    }
    let out = cmd.output().await.map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            "git binary not found on PATH — git imports shell out to your system git".to_string()
        } else {
            format!("failed to spawn git: {e}")
        }
    })?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(format!(
            "`git {}` failed: {}",
            args.join(" "),
            stderr.trim()
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// `git ls-remote` classification of a ref: (kind, remote sha). Public so
/// `perfscale install` can pin the commit a git library ref resolves to.
pub async fn ls_remote(git_url: &str, git_ref: &str) -> Result<(&'static str, String), String> {
    let out = git(&["ls-remote", "--tags", "--heads", git_url, git_ref], None).await?;
    let mut branch_sha = None;
    let mut tag_sha = None;
    let mut peeled_tag_sha = None;
    for line in out.lines() {
        let Some((sha, name)) = line.split_once('\t') else {
            continue;
        };
        if name == format!("refs/heads/{git_ref}") {
            branch_sha = Some(sha.to_string());
        } else if name == format!("refs/tags/{git_ref}") {
            tag_sha = Some(sha.to_string());
        } else if name == format!("refs/tags/{git_ref}^{{}}") {
            peeled_tag_sha = Some(sha.to_string());
        }
    }
    if let Some(sha) = peeled_tag_sha.or(tag_sha) {
        return Ok(("tag", sha));
    }
    if let Some(sha) = branch_sha {
        return Ok(("branch", sha));
    }
    Err(format!(
        "ref '{git_ref}' not found at '{git_url}' (no matching branch or tag)"
    ))
}

/// Materialize `remote` in the cache and return the checkout directory.
/// Public so `perfscale install` reuses the exact clone cache (and its
/// tag/branch/refresh semantics) for git library sources.
pub async fn git_fetch(remote: &GitImport, opts: &ImportOptions) -> Result<PathBuf, String> {
    let entry = cache_entry_dir(opts, remote);
    let repo = entry.join("repo");
    let meta_path = entry.join("meta.json");

    if repo.is_dir() {
        if let Some(meta) = std::fs::read_to_string(&meta_path)
            .ok()
            .and_then(|t| serde_json::from_str::<CacheMeta>(&t).ok())
        {
            match meta.kind.as_str() {
                // Content-addressed: a SHA can never change meaning.
                "sha" => return Ok(repo),
                "tag" if !opts.refresh => return Ok(repo),
                "branch" if !opts.refresh => {
                    let age = now_unix().saturating_sub(meta.fetched_at);
                    if age <= BRANCH_TTL_SECS {
                        return Ok(repo);
                    }
                    // TTL expired: one cheap ls-remote decides reuse vs refetch.
                    match ls_remote(&remote.git, &remote.git_ref).await {
                        Ok((_, sha)) if sha == meta.sha => {
                            write_meta(&meta_path, &meta.kind, &sha);
                            return Ok(repo);
                        }
                        Ok(_) => { /* moved — fall through to refetch */ }
                        Err(e) => {
                            // Offline: stale beats broken, but say so.
                            eprintln!(
                                "[sys] import: could not revalidate branch '{}' ({e}); \
                                 using cached checkout from {}s ago",
                                remote.git_ref, age
                            );
                            return Ok(repo);
                        }
                    }
                }
                _ => { /* refresh requested or unknown kind — refetch */ }
            }
        }
        let _ = std::fs::remove_dir_all(&entry);
    }

    // Fresh fetch into a temp sibling, then atomically move into place so a
    // concurrent run never sees a half-written checkout.
    let tmp = entry.with_extension(format!("tmp-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).map_err(|e| format!("cache dir '{}': {e}", tmp.display()))?;
    let tmp_repo = tmp.join("repo");

    let kind: &str;
    if looks_like_sha(&remote.git_ref) {
        kind = "sha";
        git(
            &["init", "--quiet", tmp_repo.to_str().unwrap_or_default()],
            None,
        )
        .await?;
        git(&["remote", "add", "origin", &remote.git], Some(&tmp_repo)).await?;
        git(
            &[
                "fetch",
                "--quiet",
                "--depth",
                "1",
                "origin",
                &remote.git_ref,
            ],
            Some(&tmp_repo),
        )
        .await
        .map_err(|e| {
            format!(
                "{e}\nhint: fetching a bare commit SHA requires the server to allow it \
                 (GitHub/GitLab do for reachable commits); use a tag or branch otherwise"
            )
        })?;
        git(
            &["checkout", "--quiet", "--detach", "FETCH_HEAD"],
            Some(&tmp_repo),
        )
        .await?;
    } else {
        kind = match ls_remote(&remote.git, &remote.git_ref).await {
            Ok((kind, _)) => kind,
            // ls-remote can fail on hosts that restrict ref listing; fall
            // back to treating the ref as a branch (mutable → revalidated).
            Err(_) => "branch",
        };
        git(
            &[
                "clone",
                "--quiet",
                "--depth",
                "1",
                "--branch",
                &remote.git_ref,
                "--single-branch",
                &remote.git,
                tmp_repo.to_str().unwrap_or_default(),
            ],
            None,
        )
        .await?;
    }
    let sha = git(&["rev-parse", "HEAD"], Some(&tmp_repo)).await?;
    write_meta(&tmp.join("meta.json"), kind, &sha);

    if let Some(parent) = entry.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    match std::fs::rename(&tmp, &entry) {
        Ok(()) => {}
        Err(_) if entry.join("repo").is_dir() => {
            // Lost a race with a concurrent run that fetched the same ref.
            let _ = std::fs::remove_dir_all(&tmp);
        }
        Err(e) => {
            let _ = std::fs::remove_dir_all(&tmp);
            return Err(format!("cache move '{}': {e}", entry.display()));
        }
    }
    Ok(repo)
}

fn write_meta(path: &Path, kind: &str, sha: &str) {
    let meta = CacheMeta {
        kind: kind.to_string(),
        sha: sha.to_string(),
        fetched_at: now_unix(),
    };
    if let Ok(json) = serde_json::to_string(&meta) {
        let _ = std::fs::write(path, json);
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// Cache sweeping (`perfscale cache clean`)
// ---------------------------------------------------------------------------

/// What a cache sweep found (and removed, unless dry-run): entry counts and
/// bytes per top-level cache area.
#[derive(Debug, Default, Clone)]
pub struct CacheSweep {
    /// `(area, entries, bytes)` per cache area (`imports`, `libraries`).
    pub areas: Vec<(String, usize, u64)>,
}

impl CacheSweep {
    pub fn total_bytes(&self) -> u64 {
        self.areas.iter().map(|(_, _, b)| b).sum()
    }

    pub fn total_entries(&self) -> usize {
        self.areas.iter().map(|(_, n, _)| n).sum()
    }

    pub fn is_empty(&self) -> bool {
        self.total_entries() == 0
    }
}

/// Remove every cached entry under `<cache>/imports` and
/// `<cache>/libraries` (or only measure, with `dry_run`). Everything there
/// is content-addressed and re-fetchable: the next `perfscale install`/`run`
/// rebuilds it from the pinned `perfscale.lock` digests, so eviction is
/// always safe — the cost is one refetch/recompile. The area directories
/// themselves stay in place.
pub fn sweep_cache(cache_dir: Option<PathBuf>, dry_run: bool) -> Result<CacheSweep, String> {
    let root = cache_dir.unwrap_or_else(default_cache_dir);
    let mut sweep = CacheSweep::default();
    for area in ["imports", "libraries"] {
        let dir = root.join(area);
        let mut entries = 0usize;
        let mut bytes = 0u64;
        let rd = match std::fs::read_dir(&dir) {
            Ok(rd) => rd,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(format!("cannot read {}: {e}", dir.display())),
        };
        for entry in rd {
            let entry = entry.map_err(|e| format!("cannot read {}: {e}", dir.display()))?;
            let path = entry.path();
            bytes += entry_size(&path)?;
            entries += 1;
            if !dry_run {
                let removed = if path.is_dir() {
                    std::fs::remove_dir_all(&path)
                } else {
                    std::fs::remove_file(&path)
                };
                removed.map_err(|e| format!("cannot remove {}: {e}", path.display()))?;
            }
        }
        sweep.areas.push((area.to_string(), entries, bytes));
    }
    Ok(sweep)
}

/// Recursive size of one cache entry (a file or a directory tree).
fn entry_size(path: &Path) -> Result<u64, String> {
    let meta =
        std::fs::metadata(path).map_err(|e| format!("cannot stat {}: {e}", path.display()))?;
    if meta.is_file() {
        return Ok(meta.len());
    }
    let mut total = 0u64;
    if meta.is_dir() {
        let rd =
            std::fs::read_dir(path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
        for entry in rd {
            let entry = entry.map_err(|e| format!("cannot read {}: {e}", path.display()))?;
            total += entry_size(&entry.path())?;
        }
    }
    Ok(total)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn tmpdir(tag: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("perfscale-import-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// `cache clean` measures and removes both cache areas; dry-run measures
    /// without touching anything. The area directories themselves stay.
    #[test]
    fn sweep_cache_measures_then_removes() {
        let root = tmpdir("sweep");
        // imports/<hash>/ tree and libraries/<sha>.{wasm,cwasm} files.
        let clone = root.join("imports").join("abc123");
        fs::create_dir_all(clone.join("src")).unwrap();
        fs::write(clone.join("src/lib.rs"), vec![0u8; 1000]).unwrap();
        fs::write(clone.join("Cargo.toml"), vec![0u8; 200]).unwrap();
        fs::create_dir_all(root.join("libraries")).unwrap();
        fs::write(root.join("libraries/deadbeef.wasm"), vec![0u8; 5000]).unwrap();
        fs::write(root.join("libraries/deadbeef.cwasm"), vec![0u8; 9000]).unwrap();

        // Dry-run: sizes reported, nothing removed.
        let sweep = sweep_cache(Some(root.clone()), true).unwrap();
        // Top-level entries: one import clone dir + two library files.
        assert_eq!(sweep.total_entries(), 3, "{sweep:?}");
        assert_eq!(sweep.total_bytes(), 1000 + 200 + 5000 + 9000);
        assert!(clone.join("src/lib.rs").exists(), "dry-run removes nothing");

        // Real sweep: entries gone, area dirs stay.
        let sweep = sweep_cache(Some(root.clone()), false).unwrap();
        assert_eq!(sweep.total_entries(), 3);
        assert!(root.join("imports").exists());
        assert!(root.join("libraries").exists());
        assert_eq!(fs::read_dir(root.join("imports")).unwrap().count(), 0);
        assert_eq!(fs::read_dir(root.join("libraries")).unwrap().count(), 0);

        // Sweeping an empty/absent cache is a no-op, not an error.
        let sweep = sweep_cache(Some(root.clone()), false).unwrap();
        assert!(sweep.is_empty());
        let sweep = sweep_cache(Some(root.join("does-not-exist")), false).unwrap();
        assert!(sweep.is_empty());
    }

    #[test]
    fn deep_merge_objects_recurse_arrays_replace() {
        let base = serde_json::json!({
            "vus": 5,
            "variables": { "region": "eu", "retries": 3 },
            "steps": [ { "use": "std/log@v1" } ]
        });
        let overlay = serde_json::json!({
            "vus": 10,
            "variables": { "region": "us" },
            "steps": [ { "use": "std/http@v1" }, { "use": "std/check@v1" } ]
        });
        let merged = deep_merge(base, overlay);
        assert_eq!(merged["vus"], 10);
        assert_eq!(merged["variables"]["region"], "us");
        assert_eq!(merged["variables"]["retries"], 3, "base keys survive");
        assert_eq!(
            merged["steps"].as_array().unwrap().len(),
            2,
            "arrays replace"
        );
    }

    #[test]
    fn deep_merge_libraries_concatenate() {
        let base = serde_json::json!({
            "libraries": [ { "use": "@std/random@v1" } ]
        });
        let overlay = serde_json::json!({
            "libraries": [ { "use": "@std/random@v1", "as": "ids" } ]
        });
        let merged = deep_merge(base, overlay);
        let libs = merged["libraries"].as_array().unwrap();
        assert_eq!(
            libs.len(),
            2,
            "imported + importing declarations concatenate"
        );
        assert_eq!(libs[0]["use"], "@std/random@v1", "base entries come first");
        assert_eq!(libs[1]["as"], "ids");

        // A non-array overlay still wins outright (garbage fails validation later).
        let merged = deep_merge(
            serde_json::json!({ "libraries": [ { "use": "@std/random@v1" } ] }),
            serde_json::json!({ "libraries": "junk" }),
        );
        assert_eq!(merged["libraries"], "junk");
    }

    #[test]
    fn import_spec_parses_all_three_forms() {
        let s: ImportSpec = serde_json::from_value(serde_json::json!("../base.yaml")).unwrap();
        assert!(matches!(s, ImportSpec::Path(p) if p == "../base.yaml"));

        let s: ImportSpec =
            serde_json::from_value(serde_json::json!("https://example.com/base.yaml")).unwrap();
        assert!(matches!(s, ImportSpec::Path(_)));

        let s: ImportSpec = serde_json::from_value(serde_json::json!({
            "git": "git@gitlab.example.com:group/repo.git",
            "ref": "v1.2.0",
            "file": "perf/config/_base.yaml"
        }))
        .unwrap();
        match s {
            ImportSpec::Git(g) => {
                assert_eq!(g.git_ref, "v1.2.0");
                assert_eq!(g.file, "perf/config/_base.yaml");
            }
            _ => panic!("expected git import"),
        }
    }

    #[test]
    fn import_spec_rejects_unknown_git_keys() {
        let err = serde_json::from_value::<ImportSpec>(serde_json::json!({
            "git": "x", "ref": "y", "file": "z", "branch": "oops"
        }));
        assert!(err.is_err());
    }

    #[test]
    fn looks_like_sha_heuristics() {
        assert!(looks_like_sha("4471101ab"));
        assert!(looks_like_sha(&"a".repeat(40)));
        assert!(!looks_like_sha("v1.2.0"));
        assert!(!looks_like_sha("main"));
        assert!(!looks_like_sha("20260811"), "all-digit refs read as tags");
        assert!(!looks_like_sha("abc"), "too short to be a SHA");
    }

    #[test]
    fn cache_key_is_stable_and_ref_sensitive() {
        let opts = ImportOptions::default();
        let a = |r: &str| GitImport {
            git: "git@example.com:o/r.git".into(),
            git_ref: r.into(),
            file: "f.yaml".into(),
        };
        assert_eq!(
            cache_entry_dir(&opts, &a("v1")),
            cache_entry_dir(&opts, &a("v1"))
        );
        assert_ne!(
            cache_entry_dir(&opts, &a("v1")),
            cache_entry_dir(&opts, &a("v2"))
        );
    }

    #[tokio::test]
    async fn local_import_merges_base_under_current() {
        let dir = tmpdir("local");
        fs::write(dir.join("_base.yaml"), "vus: 5\nvariables:\n  region: eu\n").unwrap();
        fs::write(
            dir.join("config.yaml"),
            "import: ./_base.yaml\nduration: 10s\nvariables:\n  region: us\n",
        )
        .unwrap();

        let (value, n) = load_document(&dir.join("config.yaml"), &ImportOptions::default())
            .await
            .unwrap();
        assert_eq!(n, 1);
        assert_eq!(value["vus"], 5, "inherited from base");
        assert_eq!(value["duration"], "10s");
        assert_eq!(value["variables"]["region"], "us", "local wins");
        assert!(value.get("import").is_none(), "import key consumed");
    }

    #[tokio::test]
    async fn local_import_chain_and_typed_load() {
        let dir = tmpdir("chain");
        fs::write(dir.join("a.yaml"), "vus: 2\n").unwrap();
        fs::write(dir.join("b.yaml"), "import: ./a.yaml\nduration: 5s\n").unwrap();
        fs::write(dir.join("c.yaml"), "import: ./b.yaml\nvus: 9\n").unwrap();

        let cfg = load_config_file(&dir.join("c.yaml"), &ImportOptions::default())
            .await
            .unwrap();
        assert_eq!(cfg.run.vus, 9);
        assert_eq!(cfg.run.duration, "5s");
    }

    #[tokio::test]
    async fn import_cycle_is_detected() {
        let dir = tmpdir("cycle");
        fs::write(dir.join("a.yaml"), "import: ./b.yaml\n").unwrap();
        fs::write(dir.join("b.yaml"), "import: ./a.yaml\n").unwrap();

        let err = load_document(&dir.join("a.yaml"), &ImportOptions::default())
            .await
            .unwrap_err();
        assert!(err.contains("cycle"), "unexpected error: {err}");
    }

    #[tokio::test]
    async fn self_import_is_a_cycle() {
        let dir = tmpdir("self");
        fs::write(dir.join("a.yaml"), "import: ./a.yaml\n").unwrap();
        let err = load_document(&dir.join("a.yaml"), &ImportOptions::default())
            .await
            .unwrap_err();
        assert!(err.contains("cycle"), "unexpected error: {err}");
    }

    #[tokio::test]
    async fn remote_url_import_blocked_by_default() {
        let dir = tmpdir("blocked-url");
        fs::write(
            dir.join("config.yaml"),
            "import: \"https://example.invalid/base.yaml\"\n",
        )
        .unwrap();
        let err = load_document(&dir.join("config.yaml"), &ImportOptions::default())
            .await
            .unwrap_err();
        assert!(
            err.contains("--allow-remote-import"),
            "unexpected error: {err}"
        );
    }

    #[tokio::test]
    async fn resolve_value_passes_plain_documents_through() {
        let doc = serde_json::json!({"vus": 5, "duration": "1m"});
        let (merged, resolved) = resolve_value(doc.clone(), &ImportOptions::default())
            .await
            .unwrap();
        assert_eq!(merged, doc);
        assert_eq!(resolved, 0);
    }

    #[tokio::test]
    async fn resolve_value_rejects_relative_paths() {
        let doc = serde_json::json!({"import": "../shared/_base.yaml", "vus": 5});
        let err = resolve_value(doc, &ImportOptions::default())
            .await
            .unwrap_err();
        assert!(err.contains("without a file origin"), "unexpected: {err}");
    }

    #[tokio::test]
    async fn resolve_value_blocks_remote_without_opt_in() {
        let doc = serde_json::json!({"import": "https://example.com/base.yaml"});
        let err = resolve_value(doc, &ImportOptions::default())
            .await
            .unwrap_err();
        assert!(err.contains("--allow-remote-import"), "unexpected: {err}");
    }

    #[tokio::test]
    async fn remote_guard_vetoes_url_and_git_targets() {
        let opts = ImportOptions {
            allow_remote: true,
            remote_guard: Some(std::sync::Arc::new(|target: &str| {
                Err(format!("host of '{target}' is not allowed"))
            })),
            ..Default::default()
        };
        let url_doc = serde_json::json!({"import": "https://10.0.0.1/base.yaml"});
        let err = resolve_value(url_doc, &opts).await.unwrap_err();
        assert!(err.contains("not allowed"), "unexpected: {err}");

        let git_doc = serde_json::json!({
            "import": {"git": "git@internal:o/r.git", "ref": "v1", "file": "b.yaml"}
        });
        let err = resolve_value(git_doc, &opts).await.unwrap_err();
        assert!(err.contains("not allowed"), "unexpected: {err}");
    }

    #[tokio::test]
    async fn resolve_value_follows_http_imports() {
        use axum::{routing::get, Router};

        let app = Router::new().route(
            "/base.yaml",
            get(|| async { "vus: 50\nvariables:\n  region: eu\n" }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let doc = serde_json::json!({
            "import": format!("http://{addr}/base.yaml"),
            "duration": "2m"
        });
        let opts = ImportOptions {
            allow_remote: true,
            ..Default::default()
        };
        let (merged, resolved) = resolve_value(doc, &opts).await.unwrap();
        assert_eq!(resolved, 1);
        assert_eq!(merged["vus"], 50);
        assert_eq!(merged["duration"], "2m");
        assert_eq!(merged["variables"]["region"], "eu");
    }

    #[tokio::test]
    async fn remote_git_import_blocked_by_default() {
        let dir = tmpdir("blocked-git");
        fs::write(
            dir.join("config.yaml"),
            "import:\n  git: git@example.com:o/r.git\n  ref: v1\n  file: base.yaml\n",
        )
        .unwrap();
        let err = load_document(&dir.join("config.yaml"), &ImportOptions::default())
            .await
            .unwrap_err();
        assert!(
            err.contains("--allow-remote-import"),
            "unexpected error: {err}"
        );
    }

    #[tokio::test]
    async fn test_document_import_composes_steps() {
        let dir = tmpdir("testdoc");
        fs::write(
            dir.join("_base.test.yaml"),
            "steps:\n  - use: std/log@v1\n    with: { message: base }\n",
        )
        .unwrap();
        fs::write(
            dir.join("t.test.yaml"),
            "import: ./_base.test.yaml\nsteps:\n  - use: std/http@v1\n    with: { url: https://example.com }\n",
        )
        .unwrap();

        let test = load_test_file(&dir.join("t.test.yaml"), &ImportOptions::default())
            .await
            .unwrap();
        // Arrays replace: the local steps list wins outright.
        assert_eq!(test.steps.len(), 1);
        assert_eq!(test.steps[0].action, "std/http@v1");

        // A test doc that only imports inherits the base's steps.
        fs::write(dir.join("only.test.yaml"), "import: ./_base.test.yaml\n").unwrap();
        let test = load_test_file(&dir.join("only.test.yaml"), &ImportOptions::default())
            .await
            .unwrap();
        assert_eq!(test.steps[0].action, "std/log@v1");
    }

    /// HTTP imports: served from a local axum server; relative import inside
    /// a URL-origin document resolves against that URL, and the same server
    /// exercises the merged result end to end.
    #[tokio::test]
    async fn http_import_with_relative_hop() {
        use axum::{routing::get, Router};

        let app = Router::new()
            .route(
                "/perf/base.yaml",
                get(|| async { "import: ./deeper.yaml\nvus: 3\n" }),
            )
            .route("/perf/deeper.yaml", get(|| async { "duration: 7s\n" }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let dir = tmpdir("http");
        fs::write(
            dir.join("config.yaml"),
            format!("import: \"http://{addr}/perf/base.yaml\"\nvus: 8\n"),
        )
        .unwrap();

        let opts = ImportOptions {
            allow_remote: true,
            ..Default::default()
        };
        let (value, n) = load_document(&dir.join("config.yaml"), &opts)
            .await
            .unwrap();
        assert_eq!(n, 2, "URL base plus its relative hop");
        assert_eq!(value["vus"], 8, "local overrides URL base");
        assert_eq!(value["duration"], "7s", "inherited through the hop");
    }

    #[tokio::test]
    async fn http_import_404_is_reported() {
        use axum::Router;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, Router::new()).await.unwrap() });

        let dir = tmpdir("http404");
        fs::write(
            dir.join("config.yaml"),
            format!("import: \"http://{addr}/missing.yaml\"\n"),
        )
        .unwrap();
        let opts = ImportOptions {
            allow_remote: true,
            ..Default::default()
        };
        let err = load_document(&dir.join("config.yaml"), &opts)
            .await
            .unwrap_err();
        assert!(err.contains("404"), "unexpected error: {err}");
    }

    // -- git fixtures ------------------------------------------------------

    async fn git_available() -> bool {
        git(&["--version"], None).await.is_ok()
    }

    /// Fixture git: user/system config neutralized so host-level settings
    /// (signed tags, hooks, templates) cannot break the fixtures.
    async fn fgit(args: &[&str], cwd: &Path) {
        let out = tokio::process::Command::new("git")
            .args(args)
            .current_dir(cwd)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@t")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@t")
            .output()
            .await
            .unwrap();
        assert!(
            out.status.success(),
            "fixture `git {}` failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr)
        );
    }

    /// Build a local repo with `_base.yaml` (+nested import) at tag v1 on
    /// branch main; returns (repo_url, workdir).
    async fn git_fixture(tag: &str) -> (String, PathBuf) {
        let dir = tmpdir(&format!("gitrepo-{tag}"));
        fgit(&["init", "--quiet", "-b", "main", "."], &dir).await;
        fs::create_dir_all(dir.join("perf")).unwrap();
        fs::write(
            dir.join("perf/_base.yaml"),
            "import: ./inner.yaml\nvus: 4\n",
        )
        .unwrap();
        fs::write(dir.join("perf/inner.yaml"), "variables:\n  region: eu\n").unwrap();
        fgit(&["add", "."], &dir).await;
        fgit(&["commit", "--quiet", "-m", "base"], &dir).await;
        fgit(&["tag", "v1"], &dir).await;
        (format!("file://{}", dir.display()), dir)
    }

    #[tokio::test]
    async fn git_import_tag_with_nested_relative_import() {
        if !git_available().await {
            eprintln!("skipping: git not on PATH");
            return;
        }
        let (url, _work) = git_fixture("tag").await;
        let dir = tmpdir("git-tag-doc");
        fs::write(
            dir.join("config.yaml"),
            format!(
                "import:\n  git: \"{url}\"\n  ref: v1\n  file: perf/_base.yaml\nduration: 9s\n"
            ),
        )
        .unwrap();

        let opts = ImportOptions {
            allow_remote: true,
            cache_dir: Some(tmpdir("git-tag-cache")),
            ..Default::default()
        };
        let (value, n) = load_document(&dir.join("config.yaml"), &opts)
            .await
            .unwrap();
        assert_eq!(n, 2, "git base + its in-repo relative import");
        assert_eq!(value["vus"], 4);
        assert_eq!(value["variables"]["region"], "eu");
        assert_eq!(value["duration"], "9s");

        // Second resolve hits the cache: works with the remote deleted.
        let (value2, _) = load_document(&dir.join("config.yaml"), &opts)
            .await
            .unwrap();
        assert_eq!(value2["vus"], 4);
        let meta: CacheMeta = serde_json::from_str(
            &fs::read_to_string(
                cache_entry_dir(
                    &opts,
                    &GitImport {
                        git: url.clone(),
                        git_ref: "v1".into(),
                        file: "perf/_base.yaml".into(),
                    },
                )
                .join("meta.json"),
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(meta.kind, "tag");
    }

    #[tokio::test]
    async fn git_import_branch_revalidates_after_ttl() {
        if !git_available().await {
            eprintln!("skipping: git not on PATH");
            return;
        }
        let (url, work) = git_fixture("branch").await;
        let dir = tmpdir("git-branch-doc");
        fs::write(
            dir.join("config.yaml"),
            format!("import:\n  git: \"{url}\"\n  ref: main\n  file: perf/inner.yaml\n"),
        )
        .unwrap();
        let opts = ImportOptions {
            allow_remote: true,
            cache_dir: Some(tmpdir("git-branch-cache")),
            ..Default::default()
        };

        let (value, _) = load_document(&dir.join("config.yaml"), &opts)
            .await
            .unwrap();
        assert_eq!(value["variables"]["region"], "eu");

        // Advance the branch, expire the TTL by rewriting meta, resolve again.
        fs::write(work.join("perf/inner.yaml"), "variables:\n  region: us\n").unwrap();
        fgit(&["add", "."], &work).await;
        fgit(&["commit", "--quiet", "-m", "move"], &work).await;

        let entry = cache_entry_dir(
            &opts,
            &GitImport {
                git: url.clone(),
                git_ref: "main".into(),
                file: "perf/inner.yaml".into(),
            },
        );
        let meta_path = entry.join("meta.json");
        let mut meta: CacheMeta =
            serde_json::from_str(&fs::read_to_string(&meta_path).unwrap()).unwrap();
        assert_eq!(meta.kind, "branch");
        meta.fetched_at = 1; // long past the TTL
        fs::write(&meta_path, serde_json::to_string(&meta).unwrap()).unwrap();

        let (value, _) = load_document(&dir.join("config.yaml"), &opts)
            .await
            .unwrap();
        assert_eq!(
            value["variables"]["region"], "us",
            "expired branch cache must pick up the new commit"
        );
    }

    #[tokio::test]
    async fn git_import_rejects_repo_escape() {
        if !git_available().await {
            eprintln!("skipping: git not on PATH");
            return;
        }
        let (url, _work) = git_fixture("escape").await;
        let dir = tmpdir("git-escape-doc");
        fs::write(
            dir.join("config.yaml"),
            format!("import:\n  git: \"{url}\"\n  ref: v1\n  file: ../../etc/passwd\n"),
        )
        .unwrap();
        let opts = ImportOptions {
            allow_remote: true,
            cache_dir: Some(tmpdir("git-escape-cache")),
            ..Default::default()
        };
        let err = load_document(&dir.join("config.yaml"), &opts)
            .await
            .unwrap_err();
        assert!(
            err.contains("escape") || err.contains("not found"),
            "unexpected error: {err}"
        );
    }

    // -- remote library resolution (RFC 005 phase 3) ------------------------

    fn sha_hex(bytes: &[u8]) -> String {
        let digest = Sha256::digest(bytes);
        digest.iter().map(|b| format!("{b:02x}")).collect()
    }

    fn lib_doc(dir: &Path, sha_line: &str) -> PathBuf {
        let path = dir.join("config.yaml");
        fs::write(
            &path,
            format!("libraries:\n  - use: \"https://example.com/l.wasm\"\n    capabilities: []\n{sha_line}"),
        )
        .unwrap();
        path
    }

    #[tokio::test]
    async fn remote_library_without_lockfile_points_at_install() {
        let dir = tmpdir("lib-nolock");
        let doc = lib_doc(&dir, &format!("    sha256: \"{}\"\n", "a".repeat(64)));
        let err = load_document(&doc, &ImportOptions::default())
            .await
            .unwrap_err();
        assert!(err.contains("no perfscale.lock found"), "{err}");
        assert!(err.contains("perfscale install"), "{err}");
    }

    #[tokio::test]
    async fn remote_library_without_lock_entry_points_at_install() {
        let dir = tmpdir("lib-noentry");
        let doc = lib_doc(&dir, &format!("    sha256: \"{}\"\n", "a".repeat(64)));
        fs::write(dir.join("perfscale.lock"), "version = 1\n").unwrap();
        let err = load_document(&doc, &ImportOptions::default())
            .await
            .unwrap_err();
        assert!(err.contains("no entry in"), "{err}");
        assert!(err.contains("perfscale install"), "{err}");
    }

    /// Unpinned https: the lockfile pin (computed by `perfscale install`) is
    /// the digest — resolution succeeds offline and surfaces the pin.
    #[tokio::test]
    async fn https_library_without_declared_sha256_resolves_via_lock_pin() {
        let dir = tmpdir("lib-nosha");
        let sha = sha_hex(b"wasm-bytes");
        let doc = lib_doc(&dir, "");
        fs::write(
            dir.join("perfscale.lock"),
            format!(
                "version = 1\n\n[[libraries]]\nuse = \"https://example.com/l.wasm\"\nsha256 = \"{sha}\"\n"
            ),
        )
        .unwrap();
        let opts = ImportOptions {
            cache_dir: Some(tmpdir("lib-nosha-cache")),
            ..Default::default()
        };
        let cache_path = write_library_artifact(&library_cache_root(&opts), &sha, b"wasm-bytes")
            .expect("cache write");

        let (value, _) = load_document(&doc, &opts).await.unwrap();
        let libs = value["libraries"].as_array().unwrap();
        assert_eq!(libs[0]["use"], cache_path.to_string_lossy().as_ref());
        assert_eq!(libs[0]["sha256"], sha.as_str(), "lock pin surfaced");
    }

    #[tokio::test]
    async fn https_library_sha_mismatch_is_a_hard_error() {
        let dir = tmpdir("lib-shamismatch");
        let declared = "a".repeat(64);
        let doc = lib_doc(&dir, &format!("    sha256: \"{declared}\"\n"));
        let pinned = "b".repeat(64);
        fs::write(
            dir.join("perfscale.lock"),
            format!(
                "version = 1\n\n[[libraries]]\nuse = \"https://example.com/l.wasm\"\nsha256 = \"{pinned}\"\n"
            ),
        )
        .unwrap();
        let err = load_document(&doc, &ImportOptions::default())
            .await
            .unwrap_err();
        assert!(err.contains("sha256 mismatch"), "{err}");
        assert!(err.contains(&declared) && err.contains(&pinned), "{err}");
    }

    #[tokio::test]
    async fn remote_library_cache_miss_points_at_install() {
        let dir = tmpdir("lib-cachemiss");
        let sha = sha_hex(b"wasm-bytes");
        let doc = lib_doc(&dir, &format!("    sha256: \"{sha}\"\n"));
        fs::write(
            dir.join("perfscale.lock"),
            format!(
                "version = 1\n\n[[libraries]]\nuse = \"https://example.com/l.wasm\"\nsha256 = \"{sha}\"\n"
            ),
        )
        .unwrap();
        let opts = ImportOptions {
            cache_dir: Some(tmpdir("lib-cachemiss-cache")),
            ..Default::default()
        };
        let err = load_document(&doc, &opts).await.unwrap_err();
        assert!(err.contains("artifact not in cache"), "{err}");
        assert!(err.contains("perfscale install"), "{err}");
    }

    #[tokio::test]
    async fn remote_library_resolves_to_cache_path_offline() {
        let dir = tmpdir("lib-happy");
        // Uppercase declared digest: normalized before comparison.
        let sha = sha_hex(b"wasm-bytes");
        let doc = lib_doc(&dir, &format!("    sha256: \"{}\"\n", sha.to_uppercase()));
        fs::write(
            dir.join("perfscale.lock"),
            format!(
                "version = 1\n\n[[libraries]]\nuse = \"https://example.com/l.wasm\"\nsha256 = \"{sha}\"\n"
            ),
        )
        .unwrap();
        let opts = ImportOptions {
            cache_dir: Some(tmpdir("lib-happy-cache")),
            ..Default::default()
        };
        let cache_path = write_library_artifact(&library_cache_root(&opts), &sha, b"wasm-bytes")
            .expect("cache write");

        let (value, _) = load_document(&doc, &opts).await.unwrap();
        let libs = value["libraries"].as_array().unwrap();
        assert_eq!(libs[0]["use"], cache_path.to_string_lossy().as_ref());
        assert_eq!(libs[0]["sha256"], sha.as_str(), "normalized to lowercase");
    }

    /// Cache tampering: the bytes under `<sha256>.wasm` no longer hash to
    /// the pin — a hard error at resolution, never a silent run of swapped
    /// content.
    #[tokio::test]
    async fn remote_library_cache_tamper_is_a_hard_error() {
        let dir = tmpdir("lib-tamper");
        let sha = sha_hex(b"wasm-bytes");
        let doc = lib_doc(&dir, &format!("    sha256: \"{sha}\"\n"));
        fs::write(
            dir.join("perfscale.lock"),
            format!(
                "version = 1\n\n[[libraries]]\nuse = \"https://example.com/l.wasm\"\nsha256 = \"{sha}\"\n"
            ),
        )
        .unwrap();
        let opts = ImportOptions {
            cache_dir: Some(tmpdir("lib-tamper-cache")),
            ..Default::default()
        };
        let cache_path =
            write_library_artifact(&library_cache_root(&opts), &sha, b"wasm-bytes").unwrap();
        // Attacker/corruption: same filename, different bytes.
        fs::write(&cache_path, b"swapped-bytes").unwrap();

        let err = load_document(&doc, &opts).await.unwrap_err();
        assert!(err.contains("corrupted or tampered"), "{err}");
        assert!(err.contains("perfscale install"), "{err}");
    }

    #[tokio::test]
    async fn collect_mode_gathers_declarations_without_resolving() {
        let dir = tmpdir("lib-collect");
        let sha = "a".repeat(64);
        let doc = lib_doc(&dir, &format!("    sha256: \"{sha}\"\n"));
        let collected = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let opts = ImportOptions {
            resolve_libraries: false,
            collect_libraries: Some(collected.clone()),
            ..Default::default()
        };
        // No lockfile, no cache — collect mode must not care.
        let (value, _) = load_document(&doc, &opts).await.unwrap();
        assert_eq!(value["libraries"][0]["use"], "https://example.com/l.wasm");
        let gathered = collected.lock().unwrap();
        assert_eq!(gathered.len(), 1);
        assert_eq!(
            gathered[0],
            CollectedLibrary {
                declaring_dir: dir.clone(),
                use_: "https://example.com/l.wasm".into(),
                sha256: Some(sha),
            }
        );
    }

    #[tokio::test]
    async fn git_library_ref_resolves_through_lock_and_cache() {
        let dir = tmpdir("lib-git");
        let use_ = "git+https://example.com/o/r.git@v1#lib.wasm";
        let sha = sha_hex(b"git-wasm");
        fs::write(
            dir.join("config.yaml"),
            format!("libraries:\n  - use: \"{use_}\"\n    capabilities: []\n"),
        )
        .unwrap();
        fs::write(
            dir.join("perfscale.lock"),
            format!(
                "version = 1\n\n[[libraries]]\nuse = \"{use_}\"\ncommit = \"4471101ab\"\nsha256 = \"{sha}\"\n"
            ),
        )
        .unwrap();
        let opts = ImportOptions {
            cache_dir: Some(tmpdir("lib-git-cache")),
            ..Default::default()
        };
        let cache_path =
            write_library_artifact(&library_cache_root(&opts), &sha, b"git-wasm").unwrap();
        let (value, _) = load_document(&dir.join("config.yaml"), &opts)
            .await
            .unwrap();
        assert_eq!(
            value["libraries"][0]["use"],
            cache_path.to_string_lossy().as_ref()
        );
    }

    #[test]
    fn library_artifact_write_is_atomic_and_idempotent() {
        let root = tmpdir("lib-cache-write");
        let sha = sha_hex(b"one");
        let p1 = write_library_artifact(&root, &sha, b"one").unwrap();
        assert_eq!(fs::read(&p1).unwrap(), b"one");
        // Same digest again: no rewrite, no error.
        let p2 = write_library_artifact(&root, &sha, b"one").unwrap();
        assert_eq!(p1, p2);
        assert!(
            !fs::read_dir(&root).unwrap().any(|e| e
                .unwrap()
                .file_name()
                .to_string_lossy()
                .contains("tmp")),
            "no temp files left behind"
        );
    }
}
