use clap::{Args, Parser, Subcommand};
use std::path::PathBuf;

#[derive(Parser)]
#[command(
    version,
    about = "Local knowledge base and macOS vault. Keep secrets out of command arguments."
)]
pub struct Cli {
    #[arg(long, env = "MNEMO_CORE_DIR", global = true)]
    pub data_dir: Option<PathBuf>,
    #[arg(long, default_value = "global", global = true)]
    pub scope: String,
    #[arg(long, default_value = "local", global = true)]
    pub actor: String,
    #[arg(long, default_value = "ordinary", global = true)]
    pub sensitivity: String,
    #[arg(long, default_value = "json", value_parser = ["json"], global = true)]
    pub format: String,
    /// Bypass the shared resident daemon and run compute in-process.
    #[arg(
        long,
        env = "MNEMO_NO_DAEMON",
        value_parser = clap::builder::BoolishValueParser::new(),
        global = true
    )]
    pub no_daemon: bool,
    /// Block writes until vector indexing and parallel edge building finish.
    #[arg(long, global = true)]
    pub sync_index: bool,
    #[command(subcommand)]
    pub cmd: Command,
}

#[derive(Args, Default, Clone)]
pub struct PresetMeta {
    /// Optional location attribute (e.g. "杭州").
    #[arg(long)]
    pub location: Option<String>,
    /// Optional occurrence / capture time (YYYY-MM-DD, RFC3339, or Unix seconds).
    #[arg(long)]
    pub occurred_at: Option<String>,
    /// Optional people mentioned/depicted (repeatable or comma-separated, silently deduped).
    #[arg(long)]
    pub people: Vec<String>,
    /// Optional topic(s) (repeatable or comma-separated, silently deduped).
    #[arg(long)]
    pub topic: Vec<String>,
    /// Unlimited custom attributes in `key=value` form (repeatable, silently deduped).
    #[arg(long)]
    pub attr: Vec<String>,
}

#[derive(Args, Default)]
pub struct Fields {
    /// MCP owns stdin and supplies the body literally, including a single dash.
    #[arg(skip)]
    pub literal_body: bool,
    #[arg(long)]
    pub title: Option<String>,
    #[arg(long)]
    pub summary: Option<String>,
    /// Use - to read UTF-8 text from stdin.
    #[arg(long, alias = "content")]
    pub body: Option<String>,
    #[arg(long)]
    pub tags: Option<String>,
    #[arg(long, value_parser = ["fact", "procedure", "hypothesis", "decision"])]
    pub claim_type: Option<String>,
    #[arg(long)]
    pub source: Option<String>,
    /// Replace all attachments with these resource IDs.
    #[arg(long, value_delimiter = ',', conflicts_with = "clear_files")]
    pub attach: Vec<i64>,
    #[arg(long)]
    pub clear_files: bool,
    #[command(flatten)]
    pub meta: PresetMeta,
}

#[derive(Args)]
pub struct Link {
    pub from: i64,
    pub to: i64,
    /// Open relationship kind (e.g. related, contradicts, depends_on, refines, depicts, located_at, or any custom name).
    #[arg(long, default_value = "related")]
    pub kind: String,
    /// Relationship strength / confidence weight.
    #[arg(long, default_value_t = 1.0)]
    pub weight: f64,
    /// Optional explanation or context note for this edge.
    #[arg(long, default_value = "")]
    pub note: String,
}

#[derive(Args)]
pub struct Unlink {
    pub from: i64,
    pub to: i64,
    /// Specific relationship kind to remove (optional when --origin is semantic or all).
    #[arg(long)]
    pub kind: Option<String>,
    /// Edge origin to remove: manual, semantic (also dismisses auto-relink), or all.
    #[arg(long, default_value = "manual", value_parser = ["manual", "semantic", "all"])]
    pub origin: String,
}

#[derive(Subcommand)]
pub enum TagCommand {
    /// Add one or more tags (comma-separated, silently deduplicated; does not bump version or reset vectors).
    Add {
        id: i64,
        tags: String,
        #[arg(long, default_value = "manual", value_parser = ["manual", "ai", "auto"])]
        origin: String,
    },
    /// Remove one or more tags (comma-separated, case-insensitive).
    Remove { id: i64, tags: String },
    /// Rename a tag across all items in the current scope (merges silently if target already exists).
    Rename { old_tag: String, new_tag: String },
}

#[derive(Subcommand)]
pub enum AttrCommand {
    /// Add one or more `key=value` attributes (unlimited, silently deduplicated; does not reset vectors).
    Add {
        id: i64,
        #[arg(required = true)]
        pairs: Vec<String>,
        #[arg(long, default_value = "manual", value_parser = ["manual", "ai", "auto"])]
        origin: String,
    },
    /// Replace all values for a single attribute key (silently deduplicated).
    Set {
        id: i64,
        key: String,
        #[arg(required = true)]
        values: Vec<String>,
        #[arg(long, default_value = "manual", value_parser = ["manual", "ai", "auto"])]
        origin: String,
    },
    /// Remove an attribute key (or a single value when --value is passed).
    Remove {
        id: i64,
        key: String,
        #[arg(long)]
        value: Option<String>,
    },
}

#[derive(Subcommand)]
pub enum DaemonCommand {
    /// Start the single global resident daemon (idempotent).
    Start {
        /// Idle seconds before auto-exit (0 = stay resident until explicitly stopped).
        #[arg(long, default_value_t = 0)]
        idle_secs: u64,
        /// Eagerly load the embedding model into Metal memory on startup.
        #[arg(long)]
        preload: bool,
        /// Shared model directory override (contains the GGUF weights).
        #[arg(long)]
        model_dir: Option<PathBuf>,
        /// Maximum sequence slots in the parallel batch context.
        #[arg(long, default_value_t = 16)]
        batch_seqs: u32,
        /// Token budget for the parallel batch context.
        #[arg(long, default_value_t = 8192)]
        batch_tokens: u32,
    },
    /// Inspect running daemon status, loaded model and active queues.
    Status,
    /// Gracefully stop the global daemon and mark it stopped until started again.
    Stop {
        /// Maximum seconds to wait for clean drain before SIGTERM.
        #[arg(long, default_value_t = 15)]
        timeout_secs: u64,
    },
    /// Unload model weights and tokenizer dictionary without stopping the daemon.
    Unload,
    /// Gracefully restart the global daemon.
    Restart {
        #[arg(long, default_value_t = 0)]
        idle_secs: u64,
        #[arg(long)]
        preload: bool,
        #[arg(long)]
        model_dir: Option<PathBuf>,
    },
    /// Internal foreground server entrypoint for the resident daemon.
    #[command(hide = true)]
    Serve {
        #[arg(long, default_value_t = 0)]
        idle_secs: u64,
        #[arg(long)]
        preload: bool,
        #[arg(long)]
        model_dir: Option<PathBuf>,
        #[arg(long, default_value_t = 16)]
        batch_seqs: u32,
        #[arg(long, default_value_t = 8192)]
        batch_tokens: u32,
    },
}

#[derive(Subcommand)]
pub enum Command {
    /// Control the single global resident compute & parallel indexing daemon.
    #[command(subcommand)]
    Daemon(DaemonCommand),
    /// Manage first-class item tags (add, remove, rename without resetting embeddings).
    #[command(subcommand)]
    Tag(TagCommand),
    /// List all tags and active item counts in the current scope.
    Tags {
        #[arg(long)]
        prefix: Option<String>,
        #[arg(long, default_value_t = 100)]
        limit: usize,
        #[arg(long, default_value_t = 0)]
        offset: usize,
    },
    /// Manage unlimited preset and custom key-value attributes (silently deduplicated).
    #[command(subcommand)]
    Attr(AttrCommand),
    /// Inspect all structured attributes of an item.
    Attrs {
        id: i64,
    },
    /// Print ready-to-use CLI-first Agent instructions (SKILL.md format).
    Skill,
    /// Print minimal zero-config MCP JSON snippet.
    McpConfig {
        #[arg(long)]
        bin: Option<String>,
    },
    /// Ingest any file or directory (PDF, image OCR/EXIF, Office, code, SQLite, archives, arbitrary binary).
    Ingest {
        path: PathBuf,
        #[arg(long)]
        reference: bool,
        #[arg(long)]
        title: Option<String>,
        #[arg(long)]
        summary: Option<String>,
        #[arg(long)]
        tags: Option<String>,
        /// Walk subdirectories recursively (default true for directories).
        #[arg(long, default_value_t = true, action = clap::ArgAction::Set)]
        recursive: bool,
        #[command(flatten)]
        meta: PresetMeta,
    },
    /// List possible duplicates, recorded conflicts and negative feedback.
    Review,
    #[command(subcommand)]
    Vault(VaultCommand),
    /// Serve an MCP client on stdin/stdout (zero-flag defaults to ~/.mnemo-core).
    Mcp {
        #[arg(long)]
        offline: bool,
    },
    /// Add a comment or caveat to a knowledge item version (indexed for search).
    Comment {
        id: i64,
        #[arg(long)]
        body: String,
        #[arg(long)]
        version: Option<i64>,
    },
    /// Rate a retrieved knowledge version: helpful, misleading or outdated.
    Feedback {
        id: i64,
        #[arg(long)]
        expected_version: i64,
        #[arg(value_parser = ["helpful", "misleading", "outdated"])]
        rating: String,
        #[arg(long)]
        comment: Option<String>,
    },
    /// Batch-rate multiple retrieved versions: e.g. `1:2=helpful,3:1=outdated`.
    FeedbackBatch {
        spec: String,
        #[arg(long)]
        comment: Option<String>,
    },
    /// Inspect local weights or embed ordinary text from stdin.
    #[command(subcommand)]
    Model(ModelCommand),
    Create(Fields),
    Update {
        id: i64,
        #[arg(long)]
        expected_version: i64,
        #[command(flatten)]
        fields: Fields,
    },
    Get {
        id: i64,
        #[arg(long)]
        version: Option<i64>,
    },
    History {
        id: i64,
    },
    List {
        #[arg(long)]
        archived: bool,
        #[arg(long, default_value_t = 50)]
        limit: usize,
        #[arg(long, default_value_t = 0)]
        offset: usize,
        #[arg(long)]
        include_global: bool,
        #[arg(long)]
        tag: Vec<String>,
        #[arg(long)]
        attr: Vec<String>,
        #[arg(long, value_parser = ["fact", "procedure", "hypothesis", "decision"])]
        claim_type: Option<String>,
        #[arg(long)]
        after: Option<String>,
        #[arg(long)]
        before: Option<String>,
    },
    Search {
        /// Optional free-text query (may be omitted when using --tag/--attr/--after/--before filters).
        query: Option<String>,
        #[arg(long, default_value = "hybrid", value_parser = ["fts", "hybrid", "vector"])]
        mode: String,
        /// Maximum items to return (0 = unlimited).
        #[arg(long, default_value_t = 20)]
        limit: usize,
        #[arg(long, default_value_t = 0)]
        offset: usize,
        /// Also search the `global` scope when querying inside a project/session scope.
        #[arg(long)]
        include_global: bool,
        /// Exact tag filter(s) (repeatable or comma-separated, AND intersection).
        #[arg(long)]
        tag: Vec<String>,
        /// Exact custom attribute filter(s) in `key=value` form (repeatable, AND intersection).
        #[arg(long)]
        attr: Vec<String>,
        #[arg(long, value_parser = ["fact", "procedure", "hypothesis", "decision"])]
        claim_type: Option<String>,
        /// Filter items occurring/created on or after this date/timestamp.
        #[arg(long)]
        after: Option<String>,
        /// Filter items occurring/created on or before this date/timestamp.
        #[arg(long)]
        before: Option<String>,
        /// Number of 1-hop related neighbor clues attached per hit (0 = omit).
        #[arg(long, default_value_t = 5)]
        related_limit: usize,
    },
    Archive {
        id: i64,
    },
    Unarchive {
        id: i64,
    },
    Delete {
        id: i64,
        #[arg(long)]
        expected_version: i64,
    },
    AddFile {
        path: PathBuf,
        #[arg(long)]
        reference: bool,
    },
    File {
        id: i64,
    },
    Files {
        #[arg(long)]
        query: Option<String>,
        #[arg(long, default_value_t = 100)]
        limit: usize,
    },
    RenameFile {
        id: i64,
        name: String,
    },
    RemoveFile {
        id: i64,
    },
    Link(Link),
    Unlink(Unlink),
    Related {
        id: i64,
        #[arg(long)]
        kind: Option<String>,
        #[arg(long, value_parser = ["manual", "body", "semantic"])]
        origin: Option<String>,
        #[arg(long, default_value_t = 0)]
        limit: usize,
        #[arg(long, default_value_t = 0)]
        offset: usize,
    },
    Events {
        #[arg(long, default_value_t = 100)]
        limit: usize,
    },
}

#[derive(Subcommand)]
pub enum ModelCommand {
    Download,
    Index,
    Status,
    /// Read one UTF-8 document from stdin, including newlines.
    Embed,
}

impl Command {
    pub fn is_read_only(&self) -> bool {
        matches!(
            self,
            Command::Search { .. }
                | Command::Get { .. }
                | Command::History { .. }
                | Command::List { .. }
                | Command::Tags { .. }
                | Command::Attrs { .. }
                | Command::Review
                | Command::File { .. }
                | Command::Files { .. }
                | Command::Related { .. }
                | Command::Events { .. }
                | Command::Model(ModelCommand::Status | ModelCommand::Embed)
        )
    }

    pub fn audit(&self) -> (&'static str, Option<i64>, Option<i64>) {
        use Command::*;
        let (op, id) = match self {
            Daemon(_) => ("daemon", None),
            Tag(TagCommand::Add { id, .. }) => ("tag_add", Some(*id)),
            Tag(TagCommand::Remove { id, .. }) => ("tag_remove", Some(*id)),
            Tag(TagCommand::Rename { .. }) => ("tag_rename", None),
            Tags { .. } => ("tags", None),
            Attr(AttrCommand::Add { id, .. }) => ("attr_add", Some(*id)),
            Attr(AttrCommand::Set { id, .. }) => ("attr_set", Some(*id)),
            Attr(AttrCommand::Remove { id, .. }) => ("attr_remove", Some(*id)),
            Attrs { id } => ("attrs", Some(*id)),
            Skill => ("skill", None),
            McpConfig { .. } => ("mcp_config", None),
            Ingest { .. } => ("ingest", None),
            Review => ("review", None),
            Vault(v) => (v.operation(), None),
            Mcp { .. } => ("mcp", None),
            Comment { id, .. } => ("comment", Some(*id)),
            Feedback { id, .. } => ("feedback", Some(*id)),
            FeedbackBatch { .. } => ("feedback_batch", None),
            Model(ModelCommand::Download) => ("model_download", None),
            Model(ModelCommand::Index) => ("model_index", None),
            Model(ModelCommand::Status) => ("model_status", None),
            Model(ModelCommand::Embed) => ("model_embed", None),
            Create(_) => ("create", None),
            Update { id, .. } => ("update", Some(*id)),
            Get { id, .. } => ("get", Some(*id)),
            History { id } => ("history", Some(*id)),
            List { .. } => ("list", None),
            Search { .. } => ("search", None),
            Archive { id } => ("archive", Some(*id)),
            Unarchive { id } => ("unarchive", Some(*id)),
            Delete { id, .. } => ("delete", Some(*id)),
            AddFile { .. } => ("add_file", None),
            File { id } => ("file", Some(*id)),
            Files { .. } => ("files", None),
            RenameFile { id, .. } => ("rename_file", Some(*id)),
            RemoveFile { id } => ("remove_file", Some(*id)),
            Link(l) => return ("link", Some(l.from), Some(l.to)),
            Unlink(u) => return ("unlink", Some(u.from), Some(u.to)),
            Related { id, .. } => ("related", Some(*id)),
            Events { .. } => ("events", None),
        };
        (op, id, None)
    }
}

#[derive(Subcommand, serde::Serialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum VaultCommand {
    Init,
    List,
    Add {
        #[arg(long)]
        alias: String,
    },
    Rename {
        id: String,
        #[arg(long)]
        alias: String,
    },
    Replace {
        id: String,
    },
    Remove {
        id: String,
    },
    Request {
        id: String,
        #[arg(long)]
        purpose: String,
    },
    Status,
    Revoke,
}

impl VaultCommand {
    fn operation(&self) -> &'static str {
        match self {
            Self::Init => "vault_init",
            Self::List => "vault_list",
            Self::Add { .. } => "vault_add",
            Self::Rename { .. } => "vault_rename",
            Self::Replace { .. } => "vault_replace",
            Self::Remove { .. } => "vault_remove",
            Self::Request { .. } => "vault_request",
            Self::Status => "vault_status",
            Self::Revoke => "vault_revoke",
        }
    }
}
