use clap::{Args, Parser, Subcommand, ValueEnum};
use std::path::PathBuf;

#[derive(Parser)]
#[command(
    version,
    about = "Local knowledge CLI for ordinary data only. Do not enter credentials or private documents."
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
    #[arg(long,default_value="json",value_parser=["json"],global=true)]
    pub format: String,
    #[command(subcommand)]
    pub cmd: Command,
}

#[derive(Args, Default)]
pub struct Fields {
    #[arg(long)]
    pub title: Option<String>,
    #[arg(long)]
    pub summary: Option<String>,
    /// Use - to read UTF-8 text from stdin.
    #[arg(long, alias = "content")]
    pub body: Option<String>,
    #[arg(long)]
    pub tags: Option<String>,
    #[arg(long,value_parser=["fact","procedure","hypothesis","decision"])]
    pub claim_type: Option<String>,
    #[arg(long)]
    pub source: Option<String>,
    /// Replace all attachments with these resource IDs.
    #[arg(long, value_delimiter = ',', conflicts_with = "clear_files")]
    pub attach: Vec<i64>,
    #[arg(long)]
    pub clear_files: bool,
}

#[derive(Clone, Copy, ValueEnum)]
#[value(rename_all = "snake_case")]
pub enum Relation {
    Related,
    Contradicts,
    DependsOn,
    Refines,
    DerivedFrom,
    AlternativeTo,
    ExampleOf,
    Evidence,
}
#[derive(Args)]
pub struct Link {
    pub from: i64,
    pub to: i64,
    #[arg(long, value_enum, default_value = "related")]
    pub kind: Relation,
}
#[derive(Subcommand)]
pub enum Command {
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
    },
    Search {
        query: String,
        #[arg(long,default_value="fts",value_parser=["fts","hybrid","vector"])]
        mode: String,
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
    },
    RenameFile {
        id: i64,
        name: String,
    },
    RemoveFile {
        id: i64,
    },
    Link(Link),
    Unlink(Link),
    Related {
        id: i64,
    },
    Events,
}
#[derive(Subcommand)]
pub enum ModelCommand {
    Status,
    /// Read one UTF-8 document from stdin, including newlines.
    Embed,
}
impl Command {
    pub fn audit(&self) -> (&'static str, Option<i64>, Option<i64>) {
        use Command::*;
        let (op, id) = match self {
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
            Link(l) | Unlink(l) => {
                return (
                    if matches!(self, Link(_)) {
                        "link"
                    } else {
                        "unlink"
                    },
                    Some(l.from),
                    Some(l.to),
                );
            }
            Related { id } => ("related", Some(*id)),
            Events => ("events", None),
        };
        (op, id, None)
    }
}
