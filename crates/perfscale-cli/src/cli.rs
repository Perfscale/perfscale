use std::path::PathBuf;

use clap::{ArgGroup, Args, Parser, Subcommand, ValueEnum};

use crate::error::DOCS_BASE;

fn top_level_after_help() -> String {
    format!(
        "Examples:\n  \
         perfscale run --k6 script.js                        run an existing k6 script\n  \
         perfscale run --locust locustfile.py --host <url>   run a locustfile headless\n  \
         perfscale run -f test.yaml -c config.yaml           run with the built-in engine\n  \
         perfscale serve                                     collect summaries from `run --report`\n\n\
         Documentation: {DOCS_BASE}/README.md"
    )
}

fn run_after_help() -> String {
    format!(
        "Exactly one of --k6 / --locust / --jmeter / -f selects the engine.\n\n\
         Examples:\n  \
         perfscale run --k6 script.js\n  \
         perfscale run --locust locustfile.py --host https://target.example.com -c load.yaml\n  \
         perfscale run --jmeter plan.jmx\n  \
         perfscale run -f test.yaml -c config.yaml\n  \
         perfscale run -f test.yaml -c config.yaml --quiet\n  \
         perfscale run -f test.yaml -c config.yaml --report http://localhost:7999\n  \
         perfscale run -f test.yaml -c config.yaml --report junit:junit.xml --report json:report.json\n  \
         perfscale run -f test.yaml -c config.yaml --summary-export result.json\n  \
         perfscale run --k6 script.js --summary-export \"$GITHUB_STEP_SUMMARY\" --summary-format md\n\n\
         The run exits 0 even when checks fail (that's load-test feedback, not a CLI error);\n\
         it exits 1 when the run itself can't execute (bad file, engine missing, invalid YAML).\n\n\
         Documentation: {DOCS_BASE}/cli/commands.md\n\
         YAML reference: {DOCS_BASE}/yaml-reference.md"
    )
}

fn serve_after_help() -> String {
    format!(
        "Endpoints:\n  \
         GET  /health           liveness probe, returns `ok`\n  \
         POST /api/v1/metrics   accepts the run summary {{\"lines\": [...]}} or a during-run\n                         snapshot {{\"samples\": [...], \"seq\": N}} and prints it\n  \
         GET  /ws               WebSocket echo (target for WS load tests/benchmarks)\n\n\
         Examples:\n  \
         perfscale serve                 listen on the default port 7999\n  \
         perfscale serve --port 9000     listen on a specific port\n  \
         perfscale serve --port 0        let the OS pick a free port (printed at startup)\n  \
         perfscale serve --tls           serve HTTPS with a self-signed certificate\n\n\
         Documentation: {DOCS_BASE}/cli/commands.md#perfscale-serve"
    )
}

#[derive(Parser)]
#[command(
    name = "perfscale",
    // Not `crate_version!()`: dev builds carry a `-next.N+g<sha>` stamp so a
    // local build is distinguishable from the release it follows.
    version = crate::version::VERSION,
    about = "Run k6, locust, JMeter, or native load tests from one CLI",
    after_help = top_level_after_help()
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Commands,
}

#[derive(Subcommand)]
pub enum Commands {
    /// Run a load test with k6, locust, JMeter, or the native step engine.
    /// Boxed: `RunArgs` dwarfs the other variants (`clippy::large_enum_variant`).
    Run(Box<RunArgs>),
    /// Start a local dev server that receives metrics from `perfscale run --report`.
    Serve(ServeArgs),
    /// Validate test/config YAML files without running them.
    Lint(LintArgs),
    /// Fetch remote (https/git) libraries and pin them in perfscale.lock.
    Install(InstallArgs),
    /// Build a standalone binary with the documents' WASM libraries embedded.
    Burn(BurnArgs),
    /// Convert an existing load-test script to native perfscale YAML.
    Convert(ConvertArgs),
    /// List every metric the registered families declare (name, kind, unit, description).
    Metrics,
    /// Print the JSON Schema for test or config YAML files.
    Schema(SchemaArgs),
    /// Print the perfscale manual as plain text, or install it for `man perfscale`.
    Man(ManArgs),
    /// Update perfscale to the latest release for this platform.
    #[command(name = "self-update")]
    SelfUpdate(SelfUpdateArgs),
    /// Manage the local import/library cache (~/.cache/perfscale).
    Cache(CacheArgs),
    /// Install the perfscale skill folders for a coding agent (claude/agents).
    #[command(name = "init-skills")]
    InitSkills(InitSkillsArgs),
    /// Generate coding-agent definitions (agents, MCP config, prompts) for this repo.
    #[command(name = "init-agents")]
    InitAgents(InitAgentsArgs),
}

fn init_skills_after_help() -> String {
    format!(
        "Copies the embedded skill folders (perfscale-cli, perfscale-library-sdk,\n\
         perfscale-migration-k6) into `.<loop>/skills/` — as-is, no templating.\n\
         Re-running overwrites, so skills stay in sync with the binary.\n\n\
         Examples:\n  \
         perfscale init-skills                   ./.claude/skills/<skill>\n  \
         perfscale init-skills --loop agents     ./.agents/skills/<skill>\n  \
         perfscale init-skills -g                ~/.claude/skills/<skill>\n\n\
         Documentation: {DOCS_BASE}/agents.md#perfscale-init-skills"
    )
}

#[derive(Args)]
#[command(after_help = init_skills_after_help())]
pub struct InitSkillsArgs {
    /// Agent loop to install skills for.
    #[arg(long, value_enum, default_value_t = SkillLoop::Claude)]
    pub r#loop: SkillLoop,

    /// Install into the home directory (~/.<loop>/skills) instead of the
    /// current directory.
    #[arg(short = 'g', long = "global")]
    pub global: bool,
}

/// Skill target for `perfscale init-skills`.
#[derive(Clone, Copy, Debug, ValueEnum)]
pub enum SkillLoop {
    Claude,
    Agents,
}

impl SkillLoop {
    /// Directory the loop reads skills from (`.<loop>/skills`).
    pub fn loop_dir(self) -> &'static str {
        match self {
            SkillLoop::Claude => ".claude",
            SkillLoop::Agents => ".agents",
        }
    }
}

fn init_agents_after_help() -> String {
    format!(
        "Generates the perfscale-test-{{planner,generator,healer}} agent definitions for\n\
         one coding-agent loop, registers the MCP server (`npx -y @perfscale/mcp`) in the\n\
         loop's config, and initializes the repo: specs/README.md, a seed test\n\
         (tests/seed.yaml, kept if present) and a minimal config. Re-run after every\n\
         perfscale upgrade — there is no version check.\n\n\
         Examples:\n  \
         perfscale init-agents                          claude agents + .mcp.json\n  \
         perfscale init-agents --loop vscode            VS Code agents + .vscode/mcp.json\n  \
         perfscale init-agents -c staging.config.yaml   seed against an existing config\n  \
         perfscale init-agents --prompts                also install the prompt templates\n\n\
         Documentation: {DOCS_BASE}/agents.md#perfscale-init-agents"
    )
}

#[derive(Args)]
#[command(after_help = init_agents_after_help())]
pub struct InitAgentsArgs {
    /// Agent loop to generate definitions for (default: claude — a deliberate
    /// difference from Playwright, which defaults to copilot).
    #[arg(long, value_enum, default_value_t = AgentLoop::Claude)]
    pub r#loop: AgentLoop,

    /// Existing config file used to locate or seed the target (same role as
    /// Playwright's `-c`/`--project`).
    #[arg(short = 'c', long = "config", value_name = "CONFIG.yaml")]
    pub config: Option<PathBuf>,

    /// Also install the prompt templates (plan, generate, heal, threshold)
    /// into the loop's prompt directory.
    #[arg(long)]
    pub prompts: bool,
}

/// Agent loop for `perfscale init-agents`.
#[derive(Clone, Copy, Debug, ValueEnum)]
pub enum AgentLoop {
    Claude,
    Codex,
    Copilot,
    Opencode,
    Vscode,
    #[value(name = "vscode-legacy")]
    VscodeLegacy,
}

impl std::fmt::Display for AgentLoop {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            AgentLoop::Claude => "claude",
            AgentLoop::Codex => "codex",
            AgentLoop::Copilot => "copilot",
            AgentLoop::Opencode => "opencode",
            AgentLoop::Vscode => "vscode",
            AgentLoop::VscodeLegacy => "vscode-legacy",
        })
    }
}

#[derive(Args)]
pub struct CacheArgs {
    #[command(subcommand)]
    pub action: CacheAction,
}

#[derive(Subcommand)]
pub enum CacheAction {
    /// Remove cached imports and library artifacts (they re-fetch on demand
    /// from the pinned perfscale.lock digests). `--dry-run` only measures.
    Clean(CacheCleanArgs),
}

#[derive(Args)]
pub struct CacheCleanArgs {
    /// Show what would be freed without removing anything.
    #[arg(long)]
    pub dry_run: bool,
}

fn schema_after_help() -> String {
    format!(
        "Prints the JSON Schema perfscale validates YAML files against — the same\n\
         schemas `perfscale lint` uses. Useful for IDE autocomplete and MCP/agent tooling.\n\n\
         Examples:\n  \
         perfscale schema test       schema for test definitions (steps)\n  \
         perfscale schema config     schema for run configs\n\n\
         Documentation: {DOCS_BASE}/cli/commands.md#perfscale-schema"
    )
}

#[derive(Args)]
#[command(after_help = schema_after_help())]
pub struct SchemaArgs {
    /// Which schema to print.
    #[arg(value_enum)]
    pub kind: SchemaDumpKind,
}

/// Schema selector for `perfscale schema` (no `auto` — printing needs an explicit kind).
#[derive(Clone, Copy, Debug, ValueEnum)]
pub enum SchemaDumpKind {
    Test,
    Config,
}

fn man_after_help() -> String {
    format!(
        "Prints the bundled man page as plain text — the path for Windows, which\n\
         has no man(1). On Unix, install the page once so `man perfscale` works:\n\
         `--install` writes perfscale.1 into ~/.local/share/man/man1 (override\n\
         with --dir) and refreshes the man index when mandb is available.\n\n\
         Examples:\n  \
         perfscale man                          print the manual as plain text\n  \
         perfscale man --raw                    print the roff source\n  \
         perfscale man --install                install for `man perfscale`\n  \
         perfscale man --install --dir /usr/local/share/man/man1\n\n\
         Documentation: {DOCS_BASE}/cli/commands.md#perfscale-man"
    )
}

#[derive(Args)]
#[command(after_help = man_after_help())]
pub struct ManArgs {
    /// Print the roff (man source) instead of the plain-text rendering.
    #[arg(long, conflicts_with_all = ["install", "dir"])]
    pub raw: bool,

    /// Install the man page so `man perfscale` works (default directory:
    /// ~/.local/share/man/man1 — override with --dir).
    #[arg(long)]
    pub install: bool,

    /// Man directory for --install (e.g. /usr/local/share/man/man1 for a
    /// system-wide install).
    #[arg(long, value_name = "PATH", requires = "install")]
    pub dir: Option<PathBuf>,
}

fn self_update_after_help() -> String {
    format!(
        "Downloads the release asset for this platform from GitHub Releases, verifies its\n\
         sha256 against the release's sha256sums.txt, and atomically replaces the current\n\
         executable.\n\n\
         Examples:\n  \
         perfscale self-update                       update to the latest release (asks first)\n  \
         perfscale self-update --check               only check; exit 10 if an update exists\n  \
         perfscale self-update --force               reinstall even if already up to date\n  \
         perfscale self-update --non-interactive     no confirmation prompt (scripts, CI)\n\n\
         Before downloading, the command asks for confirmation on a terminal; with stdin\n\
         not a TTY the prompt is skipped only under --non-interactive.\n\n\
         The passive \"update available\" hint printed by other commands checks at most\n\
         once per 24h, only in interactive terminals, and can be disabled with\n\
         PERFSCALE_NO_UPDATE_CHECK=1.\n\n\
         Documentation: {DOCS_BASE}/cli/commands.md#perfscale-self-update"
    )
}

#[derive(Args)]
#[command(after_help = self_update_after_help())]
pub struct SelfUpdateArgs {
    /// Only check whether an update exists (exit code 10 = update available).
    #[arg(long)]
    pub check: bool,

    /// Reinstall the latest release even if this binary is already up to date.
    #[arg(long, conflicts_with = "check")]
    pub force: bool,

    /// Download and install without the confirmation prompt (scripts, CI).
    #[arg(long)]
    pub non_interactive: bool,
}

#[derive(Args)]
#[command(group(
    ArgGroup::new("target")
        .required(true)
        .args(["k6", "locust", "jmeter", "file"]),
), after_help = run_after_help())]
pub struct RunArgs {
    /// Run a k6 script (requires `k6` on PATH; load config lives in the script's `options`).
    #[arg(long, value_name = "FILE.js")]
    pub k6: Option<PathBuf>,

    /// Run a locustfile headless (requires `locust` on PATH; combine with --host and -c).
    #[arg(long, value_name = "FILE.py")]
    pub locust: Option<PathBuf>,

    /// Run a JMeter test plan headless (requires `jmeter` on PATH; the plan
    /// owns the load shape — `-c` applies only `report:` and `after:`
    /// `std/thresholds@v1` gates; parameterize the plan with `-J`).
    #[arg(long, value_name = "FILE.jmx")]
    pub jmeter: Option<PathBuf>,

    /// JMeter property for `--jmeter` runs, repeatable:
    /// `-Jvus=50`, `-J vus=50`, or `--jmeter-property vus=50`. Values may
    /// contain `=`. The runner's own JTL settings always win over these.
    #[arg(
        short = 'J',
        long = "jmeter-property",
        value_name = "KEY=VALUE",
        conflicts_with_all = ["k6", "locust", "file"]
    )]
    pub jmeter_property: Vec<String>,

    /// Run a native perfscale test definition (YAML with a `steps:` list; requires -c).
    #[arg(
        short = 'f',
        long = "file",
        value_name = "TEST.yaml",
        requires = "config"
    )]
    pub file: Option<PathBuf>,

    /// Load config: `vus`, `duration`, optional `report.url`. Required with -f,
    /// optional load hint for --locust, ignored by --k6. With --jmeter only the
    /// `report:` block and `after:` `std/thresholds@v1` gates apply — the plan
    /// owns the load shape.
    #[arg(short = 'c', long = "config", value_name = "CONFIG.yaml")]
    pub config: Option<PathBuf>,

    /// Target base URL for --locust runs (passed through as locust's --host).
    #[arg(long, value_name = "URL")]
    pub host: Option<String>,

    /// Report destination. Repeatable. Two shapes:
    ///
    /// - `http(s)://URL` — POST the metric summary (and, when end-of-run
    ///   reporters are configured, the `report@v1` artifact) to a
    ///   `perfscale serve` instance. Overrides `report.url` from the config
    ///   file.
    /// - `json:PATH` / `junit:PATH` / `html:PATH` — write an end-of-run
    ///   report file (canonical `report@v1` JSON, JUnit XML for CI, or a
    ///   self-contained dark-themed HTML page).
    #[arg(long, value_name = "SPEC")]
    pub report: Vec<String>,

    /// Run label stamped on the report's run identity (`report@v1`
    /// `run.labels`), e.g. `--label testid=smoke --label env=staging`.
    /// Repeatable.
    #[arg(long, value_name = "KEY=VALUE")]
    pub label: Vec<String>,

    /// Suppress per-request output; errors and the final metric summary still
    /// print. The native engine (`-f`) is quiet by default — this flag matters
    /// for k6/locust/jmeter, whose own stdout it filters.
    #[arg(short = 'q', long, conflicts_with = "verbose")]
    pub quiet: bool,

    /// Native engine: print per-request lines and passing checks too. By
    /// default a native run prints only `std/log@v1` output, errors, failing
    /// checks, the `[stats]` line and the final summary — the lines are
    /// dropped at the source, which also removes their cost under load.
    #[arg(short = 'v', long)]
    pub verbose: bool,

    /// After the run, write the parsed metric summary plus run metadata
    /// (engine, VUs, duration, timestamp) to this file. Repeatable — one run
    /// can produce several exports. A `.md`/`.json` extension picks the
    /// format per file; otherwise `--summary-format` (default: JSON).
    #[arg(long, value_name = "FILE")]
    pub summary_export: Vec<PathBuf>,

    /// Format for --summary-export files without a recognized extension.
    /// `md` renders a Markdown table — handy for CI job summaries
    /// (e.g. `--summary-export "$GITHUB_STEP_SUMMARY" --summary-format md`).
    #[arg(long, value_enum, requires = "summary_export")]
    pub summary_format: Option<SummaryFormat>,

    /// Override a typed input declared in the config's `inputs:` block
    /// (issue #11). Repeatable and comma-separated:
    /// `-i users=10 -i env=prod` or `-i users=10,env=prod`. A literal comma
    /// in a value is escaped as `\,`. Precedence: `-i` beats `-e` env-file
    /// values, which beat the declaration's `default:`.
    #[arg(short = 'i', long = "input", value_name = "KEY=VALUE")]
    pub input: Vec<String>,

    /// Read input values from a KEY=VALUE env file (one per line, `#`
    /// comments allowed). Repeatable; later files override earlier ones.
    /// Only keys naming a declared input are consumed — the file may carry
    /// unrelated variables.
    #[arg(short = 'e', long = "env-file", value_name = "FILE.env")]
    pub env_file: Vec<PathBuf>,

    /// Keep every response body and header set even when no step reads
    /// them (sets `keep_response_body: true`). By default unread bodies are
    /// discarded after being read off the socket; keep them to inspect full
    /// responses while debugging.
    #[arg(long)]
    pub keep_response_body: bool,

    /// Allow `import:` in -f/-c documents to fetch over the network
    /// (http(s) URLs and git remotes). Off by default: a document must not
    /// be able to grant itself network access. Local-path imports are
    /// always allowed.
    #[arg(long)]
    pub allow_remote_import: bool,

    /// Refetch cached tag/branch git imports instead of trusting the cache
    /// (commit-SHA imports are immutable and never refetched).
    #[arg(long)]
    pub refresh_imports: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum SummaryFormat {
    Json,
    Md,
}

#[derive(Args)]
#[command(after_help = serve_after_help())]
pub struct ServeArgs {
    /// Port to listen on (0 = let the OS pick a free port).
    #[arg(long, default_value_t = 7999, value_name = "PORT")]
    pub port: u16,

    /// Serve over HTTPS with a self-signed certificate generated at startup.
    /// Clients must skip verification (`insecure: true` in std/http@v1,
    /// k6's `insecureSkipTLSVerify`, locust's `verify=False`).
    #[arg(long)]
    pub tls: bool,

    /// Do not serve the built-in dashboard on `/`. The metrics ingest API
    /// (`POST /api/v1/metrics`, `GET /api/v1/state`) keeps working — this
    /// only removes the human-facing page (and is implied on headless
    /// automation that parses stdout).
    #[arg(long)]
    pub no_ui: bool,

    /// Directory for persistent local run history (report@v1 JSONL).
    #[arg(long, default_value = ".perfscale/serve", value_name = "DIR")]
    pub data_dir: PathBuf,
}

fn lint_after_help() -> String {
    format!(
        "Validates against the generated JSON Schemas plus extra checks the schema\n\
         can't express: unknown/typo'd field names (with did-you-mean suggestions),\n\
         unknown action IDs, and per-action `with:` parameter names.\n\n\
         File kind is detected automatically (a top-level `steps:` key means test\n\
         definition, anything else is a config) — override with --schema.\n\n\
         Examples:\n  \
         perfscale lint test.yaml config.yaml\n  \
         perfscale lint --schema config load.yaml\n  \
         perfscale lint examples/*.yaml\n\n\
         Exit code: 0 when every file is valid, 1 otherwise.\n\n\
         YAML reference: {DOCS_BASE}/yaml-reference.md"
    )
}

#[derive(Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum SchemaKind {
    /// Detect per file: top-level `steps:` → test, otherwise config.
    Auto,
    /// Force the test-definition schema.
    Test,
    /// Force the config schema.
    Config,
}

#[derive(Args)]
#[command(after_help = lint_after_help())]
pub struct LintArgs {
    /// YAML files to validate.
    #[arg(required = true, value_name = "FILE.yaml")]
    pub files: Vec<PathBuf>,

    /// Which schema to validate against.
    #[arg(long, value_enum, default_value_t = SchemaKind::Auto)]
    pub schema: SchemaKind,

    /// Skip the network pass (GraphQL introspection): validate offline only.
    #[arg(long)]
    pub offline: bool,

    /// Allow `import:` in the linted documents to fetch over the network
    /// (http(s) URLs and git remotes) so the merged result can be validated.
    #[arg(long)]
    pub allow_remote_import: bool,

    /// Refetch cached tag/branch git imports instead of trusting the cache.
    #[arg(long)]
    pub refresh_imports: bool,

    /// Override a typed input declared in the config's `inputs:` block —
    /// lint resolves and prints the effective values. Same syntax as
    /// `perfscale run -i`.
    #[arg(short = 'i', long = "input", value_name = "KEY=VALUE")]
    pub input: Vec<String>,

    /// Read input values from a KEY=VALUE env file (same semantics as
    /// `perfscale run -e`).
    #[arg(short = 'e', long = "env-file", value_name = "FILE.env")]
    pub env_file: Vec<PathBuf>,
}

fn install_after_help() -> String {
    format!(
        "Fetches every remote library (`https://…` with `sha256:`, or\n\
         `git+<repo>@<ref>#<path>`) declared in the given documents — including\n\
         documents pulled in via `import:` — verifies its digest, stores it in the\n\
         content-addressed cache (<cache>/libraries/<sha256>.wasm), and writes or\n\
         updates perfscale.lock next to each declaring document. Afterwards\n\
         `perfscale run` and `perfscale lint` work fully offline.\n\n\
         Examples:\n  \
         perfscale install test.yaml config.yaml\n  \
         perfscale install test.yaml --refresh    re-resolve git refs (branches/tags)\n\n\
         The cache honors PERFSCALE_CACHE_DIR (default ~/.cache/perfscale).\n\n\
         YAML reference: {DOCS_BASE}/yaml-reference.md#libraries"
    )
}

#[derive(Args)]
#[command(after_help = install_after_help())]
pub struct InstallArgs {
    /// YAML documents whose remote libraries should be fetched and pinned.
    #[arg(required = true, value_name = "FILE.yaml")]
    pub files: Vec<PathBuf>,

    /// Re-resolve git refs (branches/tags) and refetch instead of trusting
    /// the pins in perfscale.lock.
    #[arg(long)]
    pub refresh: bool,
}

fn burn_after_help() -> String {
    format!(
        "Copies the running perfscale binary and appends the AOT-precompiled\n\
         (.cwasm) artifacts of every WASM library declared in the -f/-c documents,\n\
         behind a PFSEMBED trailer. The derived binary resolves those libraries\n\
         from itself — no .wasm files, cache, or perfscale.lock needed on the\n\
         machine it runs on. Remote refs must be installed first\n\
         (`perfscale install`).\n\n\
         Examples:\n  \
         perfscale burn -f test.yaml -c config.yaml -o ./perfscale+libs\n\n\
         Burn artifacts are tied to this perfscale build (wasmtime version,\n\
         target triple, engine configuration): re-run `perfscale burn` after\n\
         upgrading perfscale. Per-call library overhead is unchanged — burn\n\
         removes per-run compilation, not call cost.\n\n\
         YAML reference: {DOCS_BASE}/yaml-reference.md#libraries"
    )
}

#[derive(Args)]
#[command(after_help = burn_after_help())]
pub struct BurnArgs {
    /// Test YAML document(s) whose WASM libraries should be embedded.
    #[arg(short = 'f', long = "file", value_name = "TEST.yaml", required = true)]
    pub files: Vec<PathBuf>,

    /// Optional config YAML whose WASM libraries should also be embedded.
    #[arg(short = 'c', long = "config", value_name = "CONFIG.yaml")]
    pub config: Option<PathBuf>,

    /// Output path of the derived (burned) binary.
    #[arg(short = 'o', long = "output", value_name = "FILE")]
    pub output: PathBuf,
}

fn convert_after_help() -> String {
    format!(
        "Converts the statically representable part of a k6 script without running it.\n\
         Unsupported JavaScript and k6 options are hard errors with source locations.\n\n\
         Examples:\n  \
         perfscale convert k6 script.js\n  \
         perfscale convert k6 script.js -t tests/api.yaml -c config.yaml\n  \
         perfscale convert k6 script.js --force\n\n\
         Defaults write test.yaml and config.yaml in the current directory. Existing\n\
         files are never overwritten unless --force is set. Validate and run with:\n  \
         perfscale lint test.yaml config.yaml\n  \
         perfscale run -f test.yaml -c config.yaml\n\n\
         Documentation: {DOCS_BASE}/cli/commands.md#perfscale-convert-k6"
    )
}

#[derive(Args)]
#[command(after_help = convert_after_help())]
pub struct ConvertArgs {
    #[command(subcommand)]
    pub action: ConvertAction,
}

#[derive(Subcommand)]
pub enum ConvertAction {
    /// Convert a k6 JavaScript script to native test/config YAML.
    K6(ConvertK6Args),
}

#[derive(Args)]
pub struct ConvertK6Args {
    /// Existing k6 JavaScript file.
    #[arg(value_name = "FILE.js")]
    pub input: PathBuf,

    /// Native test-definition output.
    #[arg(
        short = 't',
        long = "test",
        default_value = "test.yaml",
        value_name = "TEST.yaml"
    )]
    pub test: PathBuf,

    /// Native run-config output.
    #[arg(
        short = 'c',
        long = "config",
        default_value = "config.yaml",
        value_name = "CONFIG.yaml"
    )]
    pub config: PathBuf,

    /// Replace either output file when it already exists.
    #[arg(long)]
    pub force: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Result<Cli, clap::Error> {
        Cli::try_parse_from(std::iter::once("perfscale").chain(args.iter().copied()))
    }

    #[test]
    fn lint_requires_at_least_one_file() {
        assert!(parse(&["lint"]).is_err());
    }

    #[test]
    fn schema_parses_test_and_config_kinds() {
        for (arg, expect_test) in [("test", true), ("config", false)] {
            let cli = parse(&["schema", arg]).unwrap();
            match cli.command {
                Commands::Schema(args) => match args.kind {
                    SchemaDumpKind::Test => assert!(expect_test),
                    SchemaDumpKind::Config => assert!(!expect_test),
                },
                _ => panic!("expected Schema"),
            }
        }
    }

    #[test]
    fn schema_requires_explicit_kind() {
        assert!(parse(&["schema"]).is_err());
        assert!(parse(&["schema", "auto"]).is_err());
    }

    #[test]
    fn lint_accepts_multiple_files_and_schema_override() {
        let cli = parse(&["lint", "a.yaml", "b.yaml", "--schema", "config"]).unwrap();
        match cli.command {
            Commands::Lint(args) => {
                assert_eq!(args.files.len(), 2);
                assert!(matches!(args.schema, SchemaKind::Config));
            }
            _ => panic!("expected Lint"),
        }
    }

    #[test]
    fn lint_default_schema_is_auto() {
        let cli = parse(&["lint", "a.yaml"]).unwrap();
        match cli.command {
            Commands::Lint(args) => assert!(matches!(args.schema, SchemaKind::Auto)),
            _ => panic!("expected Lint"),
        }
    }

    #[test]
    fn run_k6_alone_parses() {
        let cli = parse(&["run", "--k6", "a.js"]).unwrap();
        match cli.command {
            Commands::Run(args) => {
                assert_eq!(args.k6, Some(PathBuf::from("a.js")));
                assert!(args.locust.is_none());
                assert!(args.file.is_none());
            }
            _ => panic!("expected Run"),
        }
    }

    #[test]
    fn run_locust_with_host_and_config_parses() {
        let cli = parse(&[
            "run",
            "--locust",
            "b.py",
            "--host",
            "https://example.com",
            "-c",
            "cfg.yaml",
        ])
        .unwrap();
        match cli.command {
            Commands::Run(args) => {
                assert_eq!(args.locust, Some(PathBuf::from("b.py")));
                assert_eq!(args.host.as_deref(), Some("https://example.com"));
                assert_eq!(args.config, Some(PathBuf::from("cfg.yaml")));
            }
            _ => panic!("expected Run"),
        }
    }

    #[test]
    fn run_jmeter_alone_parses() {
        let cli = parse(&["run", "--jmeter", "plan.jmx"]).unwrap();
        match cli.command {
            Commands::Run(args) => {
                assert_eq!(args.jmeter, Some(PathBuf::from("plan.jmx")));
                assert!(args.k6.is_none());
                assert!(args.locust.is_none());
                assert!(args.file.is_none());
            }
            _ => panic!("expected Run"),
        }
    }

    #[test]
    fn run_jmeter_with_config_parses() {
        // With --jmeter, `-c` carries `report:` and `after:` thresholds
        // gates; the load shape stays with the plan.
        let cli = parse(&["run", "--jmeter", "plan.jmx", "-c", "cfg.yaml"]).unwrap();
        match cli.command {
            Commands::Run(args) => {
                assert_eq!(args.jmeter, Some(PathBuf::from("plan.jmx")));
                assert_eq!(args.config, Some(PathBuf::from("cfg.yaml")));
            }
            _ => panic!("expected Run"),
        }
    }

    #[test]
    fn run_jmeter_properties_parse_all_forms() {
        let cli = parse(&[
            "run",
            "--jmeter",
            "plan.jmx",
            "-Jvus=50",
            "-J",
            "host=example.com",
            "--jmeter-property",
            "query=a=b",
        ])
        .unwrap();
        match cli.command {
            Commands::Run(args) => {
                assert_eq!(
                    args.jmeter_property,
                    vec![
                        "vus=50".to_string(),
                        "host=example.com".to_string(),
                        "query=a=b".to_string()
                    ]
                );
            }
            _ => panic!("expected Run"),
        }
    }

    #[test]
    fn jmeter_property_requires_the_jmeter_engine() {
        // -J without --jmeter would be silently ignored — clap rejects it.
        assert!(parse(&["run", "--k6", "a.js", "-Jvus=50"]).is_err());
        assert!(parse(&["run", "--locust", "b.py", "--jmeter-property", "vus=50"]).is_err());
        assert!(parse(&["run", "-f", "t.yaml", "-c", "cfg.yaml", "-J", "vus=50"]).is_err());
        assert!(parse(&["run", "--jmeter", "plan.jmx", "-Jvus=50"]).is_ok());
    }

    #[test]
    fn run_native_file_with_config_parses() {
        let cli = parse(&["run", "-f", "t.yaml", "-c", "cfg.yaml"]).unwrap();
        match cli.command {
            Commands::Run(args) => {
                assert_eq!(args.file, Some(PathBuf::from("t.yaml")));
                assert_eq!(args.config, Some(PathBuf::from("cfg.yaml")));
            }
            _ => panic!("expected Run"),
        }
    }

    #[test]
    fn run_report_flag_parses() {
        let cli = parse(&[
            "run",
            "--k6",
            "a.js",
            "--report",
            "http://localhost:7999",
            "--report",
            "junit:out.xml",
        ])
        .unwrap();
        match cli.command {
            Commands::Run(args) => {
                assert_eq!(
                    args.report,
                    vec![
                        "http://localhost:7999".to_string(),
                        "junit:out.xml".to_string()
                    ]
                )
            }
            _ => panic!("expected Run"),
        }
    }

    #[test]
    fn run_quiet_flag_parses_long_and_short() {
        for flags in [
            &["run", "--k6", "a.js", "--quiet"],
            &["run", "--k6", "a.js", "-q"],
        ] {
            let cli = parse(flags).unwrap();
            match cli.command {
                Commands::Run(args) => assert!(args.quiet),
                _ => panic!("expected Run"),
            }
        }
    }

    #[test]
    fn run_quiet_defaults_to_false() {
        let cli = parse(&["run", "--k6", "a.js"]).unwrap();
        match cli.command {
            Commands::Run(args) => assert!(!args.quiet),
            _ => panic!("expected Run"),
        }
    }

    #[test]
    fn run_summary_export_parses_with_optional_format() {
        let cli = parse(&["run", "--k6", "a.js", "--summary-export", "out.json"]).unwrap();
        match cli.command {
            Commands::Run(args) => {
                assert_eq!(args.summary_export, vec![PathBuf::from("out.json")]);
                assert!(args.summary_format.is_none());
            }
            _ => panic!("expected Run"),
        }

        let cli = parse(&[
            "run",
            "--k6",
            "a.js",
            "--summary-export",
            "summary",
            "--summary-format",
            "md",
        ])
        .unwrap();
        match cli.command {
            Commands::Run(args) => assert_eq!(args.summary_format, Some(SummaryFormat::Md)),
            _ => panic!("expected Run"),
        }
    }

    #[test]
    fn run_summary_format_without_export_is_rejected() {
        assert!(parse(&["run", "--k6", "a.js", "--summary-format", "md"]).is_err());
    }

    #[test]
    fn run_with_no_target_flag_is_rejected() {
        assert!(parse(&["run"]).is_err());
    }

    #[test]
    fn run_with_two_target_flags_is_rejected() {
        assert!(parse(&["run", "--k6", "a.js", "--locust", "b.py"]).is_err());
        assert!(parse(&["run", "--k6", "a.js", "-f", "t.yaml", "-c", "c.yaml"]).is_err());
        assert!(parse(&["run", "--jmeter", "p.jmx", "--k6", "a.js"]).is_err());
        assert!(parse(&["run", "--jmeter", "p.jmx", "--locust", "b.py"]).is_err());
    }

    #[test]
    fn run_native_file_without_config_is_rejected() {
        assert!(parse(&["run", "-f", "t.yaml"]).is_err());
    }

    #[test]
    fn run_k6_without_config_is_allowed() {
        assert!(parse(&["run", "--k6", "a.js"]).is_ok());
    }

    #[test]
    fn serve_default_port_is_7999() {
        let cli = parse(&["serve"]).unwrap();
        match cli.command {
            Commands::Serve(args) => assert_eq!(args.port, 7999),
            _ => panic!("expected Serve"),
        }
    }

    #[test]
    fn serve_custom_port_parses() {
        let cli = parse(&["serve", "--port", "9000"]).unwrap();
        match cli.command {
            Commands::Serve(args) => assert_eq!(args.port, 9000),
            _ => panic!("expected Serve"),
        }
    }

    #[test]
    fn serve_invalid_port_is_rejected() {
        assert!(parse(&["serve", "--port", "not-a-port"]).is_err());
    }

    #[test]
    fn serve_ui_is_on_by_default_and_no_ui_disables() {
        let cli = parse(&["serve"]).unwrap();
        match cli.command {
            Commands::Serve(args) => assert!(!args.no_ui),
            _ => panic!("expected Serve"),
        }
        let cli = parse(&["serve", "--no-ui"]).unwrap();
        match cli.command {
            Commands::Serve(args) => assert!(args.no_ui),
            _ => panic!("expected Serve"),
        }
    }

    #[test]
    fn install_requires_at_least_one_file() {
        assert!(parse(&["install"]).is_err());
    }

    #[test]
    fn install_parses_files_and_refresh() {
        let cli = parse(&["install", "a.yaml", "b.yaml", "--refresh"]).unwrap();
        match cli.command {
            Commands::Install(args) => {
                assert_eq!(args.files.len(), 2);
                assert!(args.refresh);
            }
            _ => panic!("expected Install"),
        }
        let cli = parse(&["install", "a.yaml"]).unwrap();
        match cli.command {
            Commands::Install(args) => assert!(!args.refresh),
            _ => panic!("expected Install"),
        }
    }

    #[test]
    fn burn_parses_files_config_and_output() {
        let cli = parse(&["burn", "-f", "t.yaml", "-c", "cfg.yaml", "-o", "out"]).unwrap();
        match cli.command {
            Commands::Burn(args) => {
                assert_eq!(args.files, vec![PathBuf::from("t.yaml")]);
                assert_eq!(args.config, Some(PathBuf::from("cfg.yaml")));
                assert_eq!(args.output, PathBuf::from("out"));
            }
            _ => panic!("expected Burn"),
        }
    }

    #[test]
    fn burn_requires_file_and_output() {
        assert!(parse(&["burn"]).is_err());
        assert!(parse(&["burn", "-f", "t.yaml"]).is_err());
        assert!(parse(&["burn", "-o", "out"]).is_err());
    }

    #[test]
    fn unknown_subcommand_is_rejected() {
        assert!(parse(&["frobnicate"]).is_err());
    }

    #[test]
    fn man_parses_bare() {
        let cli = parse(&["man"]).unwrap();
        match cli.command {
            Commands::Man(args) => {
                assert!(!args.raw);
                assert!(!args.install);
                assert!(args.dir.is_none());
            }
            _ => panic!("expected Man"),
        }
    }

    #[test]
    fn man_raw_conflicts_with_install_and_dir() {
        assert!(parse(&["man", "--raw", "--install"]).is_err());
        assert!(parse(&["man", "--raw", "--install", "--dir", "/tmp/x"]).is_err());
    }

    #[test]
    fn man_dir_requires_install() {
        assert!(parse(&["man", "--dir", "/tmp/x"]).is_err());
    }

    #[test]
    fn man_install_with_dir_parses() {
        let cli = parse(&["man", "--install", "--dir", "/tmp/x"]).unwrap();
        match cli.command {
            Commands::Man(args) => {
                assert!(args.install);
                assert_eq!(args.dir, Some(PathBuf::from("/tmp/x")));
            }
            _ => panic!("expected Man"),
        }
    }
}
