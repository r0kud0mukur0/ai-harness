//! Revision-checked artifact commands. No command retries a document mutation.
use crate::client::Client;
use anyhow::{Context, ensure};
use clap::{Args, Subcommand, ValueEnum};
use reqwest::Method;
use serde_json::{Value, json};
use std::{
    fs::OpenOptions,
    io::{IsTerminal, Read, Write},
    path::PathBuf,
};

const LIMIT: usize = 512 * 1024;

#[derive(Subcommand)]
pub enum Command {
    /// List artifacts accessible to this account
    List,
    /// Show an artifact.
    Get {
        id: String,
    },
    /// Create a whiteboard, sheet or dashboard.
    Create {
        #[arg(value_enum)]
        kind: Kind,
        title: String,
        #[arg(long)]
        file: Option<PathBuf>,
        /// Put the artifact in this project (id)
        #[arg(long)]
        project: Option<uuid::Uuid>,
    },
    /// Rename an artifact.
    Rename {
        id: String,
        title: String,
    },
    /// Delete an artifact.
    Delete {
        id: String,
        #[arg(long)]
        yes: bool,
    },
    /// Read or replace a whole artifact document as JSON.
    ///
    /// Read or replace a complete document (JSON file or - for stdin)
    Document {
        #[command(subcommand)]
        command: DocumentCommand,
    },
    /// Show calculated values for a sheet tab, range or chart.
    ///
    /// Authoritative saved values; select a tab/range or chart
    Computed {
        id: String,
        #[arg(long)]
        tab: Option<String>,
        #[arg(long)]
        range: Option<String>,
        #[arg(long)]
        chart: Option<String>,
    },
    /// Edit whiteboard elements and connectors, or export SVG.
    Board {
        #[command(subcommand)]
        command: BoardCommand,
    },
    /// Edit sheet cells, ranges and tabs, or import and export CSV.
    Sheet {
        #[command(subcommand)]
        command: SheetCommand,
    },
    /// List, add or remove dashboard charts.
    Chart {
        #[command(subcommand)]
        command: ChartCommand,
    },
    /// Who can view or edit an artifact.
    Members {
        #[command(subcommand)]
        command: MembersCommand,
    },
    /// Earlier versions of an artifact, and restoring one.
    History {
        #[command(subcommand)]
        command: HistoryCommand,
    },
    /// Replace an artifact document from a JSON file.
    ///
    /// Replace a document from JSON; requires --revision and confirmation
    Import(Replace),
    /// Save an artifact document as JSON, to stdout or a new file.
    ///
    /// Export lossless document JSON, to stdout or a new file
    Export(Output),
}
#[derive(Clone, Copy, ValueEnum)]
pub enum Kind {
    Whiteboard,
    Sheet,
    Dashboard,
}
impl Kind {
    fn name(self) -> &'static str {
        match self {
            Self::Whiteboard => "whiteboard",
            Self::Sheet => "sheet",
            Self::Dashboard => "dashboard",
        }
    }
}
#[derive(Clone, Copy, ValueEnum)]
pub enum Role {
    View,
    Edit,
}
#[derive(Args)]
pub struct Edit {
    pub id: String,
    /// Exact saved revision; a mismatch is an error, never an automatic rebase
    #[arg(long)]
    pub revision: u64,
}
#[derive(Args)]
pub struct Replace {
    #[command(flatten)]
    edit: Edit,
    #[arg(long)]
    file: PathBuf,
    #[arg(long)]
    yes: bool,
}
#[derive(Args)]
pub struct Output {
    id: String,
    /// Create a new file; existing files are never overwritten
    #[arg(long)]
    output: Option<PathBuf>,
}
#[derive(Subcommand)]
pub enum DocumentCommand {
    /// Print the document as JSON.
    Get { id: String },
    /// Replace the document from a JSON file.
    Set(Replace),
}
#[derive(Subcommand)]
pub enum BoardCommand {
    /// Add, replace or remove whiteboard elements.
    Element {
        #[command(subcommand)]
        command: ObjectCommand,
    },
    /// Add, replace or remove lines between elements.
    Connector {
        #[command(subcommand)]
        command: ObjectCommand,
    },
    /// Export the entire board as escaped, self-contained SVG
    Svg(Output),
}
#[derive(Subcommand)]
pub enum ObjectCommand {
    /// Add or replace an object from JSON (including its id).
    ///
    /// Add or replace an object supplied as JSON (including its id)
    Put(Replace),
    /// Remove an object by id.
    Remove {
        #[command(flatten)]
        edit: Edit,
        object_id: String,
        #[arg(long)]
        yes: bool,
    },
}
#[derive(Subcommand)]
pub enum SheetCommand {
    /// Read, set or clear one cell.
    Cell {
        #[command(subcommand)]
        command: CellCommand,
    },
    /// Read or set a block of cells.
    Range {
        #[command(subcommand)]
        command: RangeCommand,
    },
    /// List, add, rename, remove or select tabs.
    Tab {
        #[command(subcommand)]
        command: TabCommand,
    },
    /// Import or export one tab as CSV.
    Csv {
        #[command(subcommand)]
        command: CsvCommand,
    },
}
#[derive(Subcommand)]
pub enum CellCommand {
    /// Show a cell value and formula.
    Get {
        id: String,
        tab: String,
        address: String,
    },
    /// Set raw text/formula, preserving formatting unless --format is supplied
    Set {
        #[command(flatten)]
        edit: Edit,
        tab: String,
        address: String,
        #[arg(allow_hyphen_values = true)]
        value: String,
        #[arg(long)]
        format: Option<PathBuf>,
    },
    /// Empty a cell.
    Clear {
        #[command(flatten)]
        edit: Edit,
        tab: String,
        address: String,
        #[arg(long)]
        yes: bool,
    },
}
#[derive(Subcommand)]
pub enum RangeCommand {
    /// Read server-calculated values for an explicit bounded range
    Get {
        id: String,
        tab: String,
        range: String,
    },
    /// Apply a rectangular JSON matrix of strings from a starting cell
    Set {
        #[command(flatten)]
        edit: Edit,
        tab: String,
        start: String,
        #[arg(long)]
        file: PathBuf,
        #[arg(long)]
        yes: bool,
    },
}
#[derive(Subcommand)]
pub enum TabCommand {
    /// List tabs.
    List {
        id: String,
    },
    /// Add a tab.
    Add {
        #[command(flatten)]
        edit: Edit,
        name: String,
        #[arg(long)]
        tab_id: Option<String>,
        #[arg(long, default_value_t = 12)]
        rows: u64,
        #[arg(long, default_value_t = 8)]
        columns: u64,
    },
    /// Rename or resize a tab.
    Update {
        #[command(flatten)]
        edit: Edit,
        tab: String,
        #[arg(long)]
        name: Option<String>,
        #[arg(long)]
        rows: Option<u64>,
        #[arg(long)]
        columns: Option<u64>,
    },
    /// Remove a tab.
    Remove {
        #[command(flatten)]
        edit: Edit,
        tab: String,
        #[arg(long)]
        yes: bool,
    },
    /// Make a tab the one that opens first.
    Select {
        #[command(flatten)]
        edit: Edit,
        tab: String,
    },
}
#[derive(Subcommand)]
pub enum CsvCommand {
    /// Replace one tab; formula-like text is neutralized, other tabs are retained
    Import {
        #[command(flatten)]
        edit: Edit,
        tab: String,
        #[arg(long)]
        file: PathBuf,
        #[arg(long)]
        yes: bool,
    },
    /// Safe literal CSV (use JSON for lossless formula/format round trips)
    Export {
        id: String,
        tab: String,
        #[arg(long)]
        output: Option<PathBuf>,
    },
}
#[derive(Subcommand)]
pub enum ChartCommand {
    /// List charts.
    List {
        id: String,
    },
    /// Add or replace a chart from JSON.
    Put(Replace),
    /// Remove a chart.
    Remove {
        #[command(flatten)]
        edit: Edit,
        chart: String,
        #[arg(long)]
        yes: bool,
    },
}
#[derive(Subcommand)]
pub enum MembersCommand {
    /// List who can open the artifact.
    List {
        id: String,
    },
    /// Give someone view or edit access.
    Grant {
        id: String,
        email: String,
        #[arg(value_enum)]
        role: Role,
    },
    /// Remove someone's access.
    Revoke {
        id: String,
        user_id: String,
        #[arg(long)]
        yes: bool,
    },
}
#[derive(Subcommand)]
pub enum HistoryCommand {
    /// List earlier versions.
    List {
        id: String,
    },
    /// Show one earlier version.
    Show {
        id: String,
        revision: u64,
    },
    /// Restore an earlier version.
    Restore {
        #[command(flatten)]
        edit: Edit,
        historical_revision: u64,
        #[arg(long)]
        yes: bool,
    },
}

fn print(value: &Value, compact: bool) -> anyhow::Result<()> {
    if compact {
        writeln!(std::io::stdout().lock(), "{}", serde_json::to_string(value)?)?;
    } else {
        crate::output::human(value);
    }
    Ok(())
}
fn confirm(yes: bool, action: &str) -> anyhow::Result<()> {
    if yes {
        return Ok(());
    }
    ensure!(
        std::io::stdin().is_terminal(),
        "{action} requires --yes when stdin is redirected (including --file -)"
    );
    eprint!("{action}? Type yes to continue: ");
    std::io::stderr().flush()?;
    let mut answer = String::new();
    std::io::stdin().read_line(&mut answer)?;
    ensure!(answer.trim() == "yes", "cancelled; nothing changed");
    Ok(())
}
fn read_text(path: &PathBuf) -> anyhow::Result<String> {
    let input: Box<dyn Read> = if path.as_os_str() == "-" {
        Box::new(std::io::stdin())
    } else {
        Box::new(std::fs::File::open(path).with_context(|| format!("opening {}", path.display()))?)
    };
    let mut bytes = Vec::new();
    input.take((LIMIT + 1) as u64).read_to_end(&mut bytes)?;
    ensure!(bytes.len() <= LIMIT, "input exceeds 512 KiB");
    String::from_utf8(bytes).context("input must be UTF-8")
}
fn read_json(path: &PathBuf) -> anyhow::Result<Value> {
    serde_json::from_str(&read_text(path)?).context("invalid JSON input")
}
fn object(value: &Value) -> anyhow::Result<()> {
    ensure!(value.is_object(), "expected a JSON object");
    Ok(())
}
fn uuid(value: &str) -> anyhow::Result<()> {
    uuid::Uuid::parse_str(value).context("expected a full UUID")?;
    Ok(())
}
async fn path(client: &Client, id: &str) -> anyhow::Result<String> {
    if uuid::Uuid::parse_str(id).is_ok() {
        return Ok(format!("/v1/artifacts/{id}"));
    }
    ensure!(!id.is_empty(), "artifact id is required");
    let list = client.get("/v1/artifacts").await?;
    let matches: Vec<_> = list["data"]
        .as_array()
        .context("missing artifact list")?
        .iter()
        .filter_map(|v| v["id"].as_str())
        .filter(|v| v.starts_with(id))
        .collect();
    ensure!(
        matches.len() == 1,
        "artifact id prefix must match exactly one accessible artifact; use its full UUID"
    );
    Ok(format!("/v1/artifacts/{}", matches[0]))
}
async fn get(client: &Client, id: &str) -> anyhow::Result<(String, Value)> {
    let path = path(client, id).await?;
    let result = client.get(&path).await?;
    let artifact = result
        .get("artifact")
        .context("server omitted artifact")?
        .clone();
    Ok((path, artifact))
}
async fn edit(client: &Client, args: &Edit, kind: Option<&str>) -> anyhow::Result<(String, Value)> {
    ensure!(args.revision > 0, "--revision must be positive");
    let (path, artifact) = get(client, &args.id).await?;
    ensure!(
        artifact["revision"].as_u64() == Some(args.revision),
        "revision conflict: expected {}, server has {}; read the latest document and review your changes",
        args.revision,
        artifact["revision"]
    );
    ensure!(artifact["can_edit"] == true, "this artifact is read-only");
    if let Some(kind) = kind {
        ensure!(artifact["kind"] == kind, "expected a {kind} artifact")
    }
    object(&artifact["document"])?;
    Ok((path, artifact["document"].clone()))
}
async fn save(
    client: &Client,
    path: &str,
    revision: u64,
    document: Value,
) -> anyhow::Result<Value> {
    object(&document)?;
    ensure!(
        serde_json::to_vec(&document)?.len() <= LIMIT,
        "document exceeds 512 KiB"
    );
    client
        .call(
            Method::PATCH,
            path,
            Some(&json!({"revision":revision,"document":document})),
        )
        .await
}
fn array<'a>(document: &'a mut Value, key: &str) -> anyhow::Result<&'a mut Vec<Value>> {
    document[key]
        .as_array_mut()
        .with_context(|| format!("document has no {key} array"))
}
fn tab<'a>(document: &'a mut Value, id: &str) -> anyhow::Result<&'a mut Value> {
    array(document, "tabs")?
        .iter_mut()
        .find(|t| t["id"] == id)
        .context("tab not found (use its exact id)")
}
fn coordinate(address: &str) -> anyhow::Result<(usize, usize)> {
    let split = address
        .bytes()
        .take_while(|v| v.is_ascii_uppercase())
        .count();
    ensure!(
        (1..=2).contains(&split) && split < address.len(),
        "invalid cell address: {address}"
    );
    let digits = &address[split..];
    ensure!(
        !digits.starts_with('0') && digits.len() <= 3 && digits.bytes().all(|v| v.is_ascii_digit()),
        "invalid cell address: {address}"
    );
    let column = address[..split]
        .bytes()
        .fold(0usize, |n, v| n * 26 + (v - b'A' + 1) as usize);
    let row: usize = digits.parse()?;
    ensure!(
        (1..=52).contains(&column) && (1..=200).contains(&row),
        "cell outside A1:AZ200: {address}"
    );
    Ok((row, column))
}
fn address(row: usize, mut column: usize) -> String {
    let mut chars = Vec::new();
    while column > 0 {
        chars.push((b'A' + ((column - 1) % 26) as u8) as char);
        column = (column - 1) / 26;
    }
    format!("{}{row}", chars.iter().rev().collect::<String>())
}
fn in_tab(tab: &Value, address: &str) -> anyhow::Result<()> {
    let (row, col) = coordinate(address)?;
    ensure!(
        row as u64 <= tab["rows"].as_u64().unwrap_or(0)
            && col as u64 <= tab["columns"].as_u64().unwrap_or(0),
        "cell {address} is outside this tab's declared dimensions"
    );
    Ok(())
}
fn cell(
    tab: &mut Value,
    address: &str,
    value: String,
    format: Option<Value>,
) -> anyhow::Result<()> {
    in_tab(tab, address)?;
    ensure!(
        value.chars().count() <= 4000,
        "cell text exceeds 4,000 characters"
    );
    let cells = tab["cells"]
        .as_object_mut()
        .context("tab cells are not an object")?;
    let format = format.or_else(|| cells.get(address).and_then(|v| v.get("format")).cloned());
    if value.is_empty() && format.is_none() {
        cells.remove(address);
    } else {
        let mut next = json!({"value":value});
        if let Some(format) = format {
            object(&format)?;
            next["format"] = format;
        }
        cells.insert(address.into(), next);
    }
    Ok(())
}
fn upsert(document: &mut Value, collection: &str, item: Value) -> anyhow::Result<()> {
    object(&item)?;
    let id = item["id"]
        .as_str()
        .filter(|s| !s.is_empty())
        .context("object requires an id")?;
    let rows = array(document, collection)?;
    if let Some(index) = rows.iter().position(|v| v["id"] == id) {
        rows[index] = item
    } else {
        rows.push(item)
    }
    Ok(())
}
fn remove(document: &mut Value, collection: &str, id: &str) -> anyhow::Result<()> {
    let rows = array(document, collection)?;
    let index = rows
        .iter()
        .position(|v| v["id"] == id)
        .context("object not found (use its exact id)")?;
    rows.remove(index);
    Ok(())
}
fn export(text: String, output: Option<PathBuf>, compact: bool) -> anyhow::Result<()> {
    if let Some(path) = output {
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&path).with_context(|| {
            format!(
                "creating {}; existing files are never overwritten",
                path.display()
            )
        })?;
        file.write_all(text.as_bytes())?;
        file.sync_all()?;
        print(&json!({"output":path,"bytes":text.len()}), compact)
    } else if compact {
        print(&json!({"content":text}), true)
    } else {
        std::io::stdout().lock().write_all(text.as_bytes())?;
        Ok(())
    }
}

pub async fn run(client: &Client, command: Command, compact: bool) -> anyhow::Result<()> {
    let result = match command {
        Command::List => client.get("/v1/artifacts").await?,
        Command::Get { id } => { let (_,artifact)=get(client,&id).await?; json!({"artifact":artifact}) },
        Command::Create { kind,title,file,project } => { let mut body=json!({"kind":kind.name(),"title":title}); if let Some(project)=project { body["project_id"]=json!(project); } if let Some(file)=file { body["document"]=read_json(&file)?; object(&body["document"])?; } client.post("/v1/artifacts",&body).await? },
        Command::Rename { id,title } => client.call(Method::PATCH,&path(client,&id).await?,Some(&json!({"title":title}))).await?,
        Command::Delete { id,yes } => { confirm(yes,"Permanently delete artifact, history and access")?; client.delete(&path(client,&id).await?,None).await?; json!({"deleted":true}) },
        Command::Document { command: DocumentCommand::Get {id} } => get(client,&id).await?.1["document"].clone(),
        Command::Document { command: DocumentCommand::Set(args) } | Command::Import(args) => {
            confirm(args.yes,"Replace the entire document")?; let next=read_json(&args.file)?; let (path,_)=edit(client,&args.edit,None).await?; save(client,&path,args.edit.revision,next).await?
        },
        Command::Export(args) => { let document=get(client,&args.id).await?.1["document"].clone(); return export(serde_json::to_string_pretty(&document)?+"\n",args.output,compact) },
        Command::Computed { id,tab,range,chart } => computed(client,&id,tab.as_deref(),range.as_deref(),chart.as_deref()).await?,
        Command::Board { command: BoardCommand::Svg(args) } => { let (_,artifact)=get(client,&args.id).await?; ensure!(artifact["kind"]=="whiteboard","expected a whiteboard"); return export(svg(&artifact["document"] )?,args.output,compact) },
        Command::Board { command } => {
            let (collection,command)=match command { BoardCommand::Element {command}=>("elements",command), BoardCommand::Connector {command}=>("connectors",command), BoardCommand::Svg(_)=>unreachable!() };
            match command {
                ObjectCommand::Put(args) => { confirm(args.yes,"Add or replace board object")?; let item=read_json(&args.file)?; let (path,mut doc)=edit(client,&args.edit,Some("whiteboard")).await?; upsert(&mut doc,collection,item)?; save(client,&path,args.edit.revision,doc).await? },
                ObjectCommand::Remove { edit:args,object_id,yes } => { confirm(yes,"Remove board object and any attached connectors")?; let (path,mut doc)=edit(client,&args,Some("whiteboard")).await?; remove(&mut doc,collection,&object_id)?; if collection=="elements" { array(&mut doc,"connectors")?.retain(|v|v["from"]!=object_id && v["to"]!=object_id); } save(client,&path,args.revision,doc).await? }
            }
        },
        Command::Sheet {command} => return run_sheet(client,command,compact).await,
        Command::Chart {command} => match command {
            ChartCommand::List {id} => { let (_,v)=get(client,&id).await?; ensure!(v["kind"]=="dashboard","expected a dashboard"); json!({"data":v["document"]["charts"]}) },
            ChartCommand::Put(args) => { confirm(args.yes,"Add or replace chart")?; let item=read_json(&args.file)?; let (path,mut doc)=edit(client,&args.edit,Some("dashboard")).await?; upsert(&mut doc,"charts",item)?; save(client,&path,args.edit.revision,doc).await? },
            ChartCommand::Remove {edit:args,chart,yes} => { confirm(yes,"Remove chart")?; let (path,mut doc)=edit(client,&args,Some("dashboard")).await?; remove(&mut doc,"charts",&chart)?; save(client,&path,args.revision,doc).await? }
        },
        Command::Members {command} => match command {
            MembersCommand::List {id} => client.get(&format!("{}/members",path(client,&id).await?)).await?,
            MembersCommand::Grant {id,email,role} => client.post(&format!("{}/members",path(client,&id).await?),&json!({"email":email,"role":match role {Role::View=>"view",Role::Edit=>"edit"}})).await?,
            MembersCommand::Revoke {id,user_id,yes} => { confirm(yes,"Revoke member access")?; uuid(&user_id)?; client.delete(&format!("{}/members/{user_id}",path(client,&id).await?),None).await?; json!({"revoked":true}) }
        },
        Command::History {command} => match command {
            HistoryCommand::List {id} => client.get(&format!("{}/history",path(client,&id).await?)).await?,
            HistoryCommand::Show {id,revision} => { let result=client.get(&format!("{}/history",path(client,&id).await?)).await?; result["data"].as_array().context("missing history")?.iter().find(|v|v["revision"]==revision).context("revision not in the latest 50 history entries")?.clone() },
            HistoryCommand::Restore {edit:args,historical_revision,yes} => { confirm(yes,"Restore historical document as a new revision")?; let (path,_)=edit(client,&args,None).await?; client.post(&format!("{path}/history/{historical_revision}/restore"),&json!({"revision":args.revision})).await? }
        }
    };
    print(&result, compact)
}

async fn computed(
    client: &Client,
    id: &str,
    tab: Option<&str>,
    range: Option<&str>,
    chart: Option<&str>,
) -> anyhow::Result<Value> {
    let mut query = Vec::new();
    for (key, value) in [("tab_id", tab), ("range", range), ("chart_id", chart)] {
        if let Some(value) = value {
            query.push(format!("{key}={}", crate::urlencode(value)))
        }
    }
    client
        .get(&format!(
            "{}/computed?{}",
            path(client, id).await?,
            query.join("&")
        ))
        .await
}
async fn run_sheet(client: &Client, command: SheetCommand, compact: bool) -> anyhow::Result<()> {
    let result = match command {
        SheetCommand::Cell {
            command:
                CellCommand::Get {
                    id,
                    tab: tab_id,
                    address,
                },
        } => {
            let (_, v) = get(client, &id).await?;
            ensure!(v["kind"] == "sheet", "expected a sheet");
            let mut doc = v["document"].clone();
            let t = tab(&mut doc, &tab_id)?;
            in_tab(t, &address)?;
            json!({"address":address,"cell":t["cells"][&address],"revision":v["revision"]})
        }
        SheetCommand::Cell {
            command:
                CellCommand::Set {
                    edit: args,
                    tab: tab_id,
                    address,
                    value,
                    format,
                },
        } => {
            let format = format.map(|p| read_json(&p)).transpose()?;
            let (path, mut doc) = edit(client, &args, Some("sheet")).await?;
            cell(tab(&mut doc, &tab_id)?, &address, value, format)?;
            save(client, &path, args.revision, doc).await?
        }
        SheetCommand::Cell {
            command:
                CellCommand::Clear {
                    edit: args,
                    tab: tab_id,
                    address,
                    yes,
                },
        } => {
            confirm(yes, "Clear cell value and formatting")?;
            let (path, mut doc) = edit(client, &args, Some("sheet")).await?;
            let t = tab(&mut doc, &tab_id)?;
            in_tab(t, &address)?;
            t["cells"]
                .as_object_mut()
                .context("invalid cells")?
                .remove(&address);
            save(client, &path, args.revision, doc).await?
        }
        SheetCommand::Range {
            command: RangeCommand::Get { id, tab, range },
        } => computed(client, &id, Some(&tab), Some(&range), None).await?,
        SheetCommand::Range {
            command:
                RangeCommand::Set {
                    edit: args,
                    tab: tab_id,
                    start,
                    file,
                    yes,
                },
        } => {
            confirm(yes, "Replace values in selected range")?;
            let matrix = read_json(&file)?;
            let rows = matrix
                .as_array()
                .context("expected a rectangular JSON array of string arrays")?;
            ensure!(
                !rows.is_empty() && rows.len() <= 200,
                "matrix needs 1–200 rows"
            );
            let width = rows[0]
                .as_array()
                .context("matrix rows must be arrays")?
                .len();
            ensure!((1..=52).contains(&width), "matrix needs 1–52 columns");
            let (r, c) = coordinate(&start)?;
            let (path, mut doc) = edit(client, &args, Some("sheet")).await?;
            let t = tab(&mut doc, &tab_id)?;
            for (ri, row) in rows.iter().enumerate() {
                let row = row.as_array().context("matrix rows must be arrays")?;
                ensure!(row.len() == width, "matrix must be rectangular");
                for (ci, v) in row.iter().enumerate() {
                    cell(
                        t,
                        &address(r + ri, c + ci),
                        v.as_str().context("matrix cells must be strings")?.into(),
                        None,
                    )?;
                }
            }
            save(client, &path, args.revision, doc).await?
        }
        SheetCommand::Tab {
            command: TabCommand::List { id },
        } => {
            let (_, v) = get(client, &id).await?;
            ensure!(v["kind"] == "sheet", "expected a sheet");
            json!({"active_tab":v["document"]["active_tab"],"data":v["document"]["tabs"],"revision":v["revision"]})
        }
        SheetCommand::Tab { command } => {
            let (args, action) = match command {
                TabCommand::Add {
                    edit,
                    name,
                    tab_id,
                    rows,
                    columns,
                } => (
                    edit,
                    TabAction::Add {
                        name,
                        id: tab_id.unwrap_or_else(|| uuid::Uuid::new_v4().to_string()),
                        rows,
                        columns,
                    },
                ),
                TabCommand::Update {
                    edit,
                    tab,
                    name,
                    rows,
                    columns,
                } => (
                    edit,
                    TabAction::Update {
                        id: tab,
                        name,
                        rows,
                        columns,
                    },
                ),
                TabCommand::Remove { edit, tab, yes } => {
                    confirm(yes, "Delete tab and all its cells")?;
                    (edit, TabAction::Remove(tab))
                }
                TabCommand::Select { edit, tab } => (edit, TabAction::Select(tab)),
                TabCommand::List { .. } => unreachable!(),
            };
            let (path, mut doc) = edit(client, &args, Some("sheet")).await?;
            change_tab(&mut doc, action)?;
            save(client, &path, args.revision, doc).await?
        }
        SheetCommand::Csv {
            command:
                CsvCommand::Import {
                    edit: args,
                    tab: tab_id,
                    file,
                    yes,
                },
        } => {
            confirm(yes, "Replace tab cells with safe literal CSV")?;
            let rows = parse_csv(&read_text(&file)?)?;
            let (path, mut doc) = edit(client, &args, Some("sheet")).await?;
            let t = tab(&mut doc, &tab_id)?;
            t["rows"] = json!(rows.len().max(12));
            t["columns"] = json!(rows.iter().map(Vec::len).max().unwrap_or(0).max(8));
            t["cells"] = json!({});
            for (r, row) in rows.iter().enumerate() {
                for (c, value) in row.iter().enumerate() {
                    if !value.is_empty() {
                        cell(t, &address(r + 1, c + 1), safe_csv(value), None)?;
                    }
                }
            }
            save(client, &path, args.revision, doc).await?
        }
        SheetCommand::Csv {
            command:
                CsvCommand::Export {
                    id,
                    tab: tab_id,
                    output,
                },
        } => {
            let (_, v) = get(client, &id).await?;
            ensure!(v["kind"] == "sheet", "expected a sheet");
            let mut doc = v["document"].clone();
            return export(csv(tab(&mut doc, &tab_id)?)?, output, compact);
        }
    };
    print(&result, compact)
}
enum TabAction {
    Add {
        name: String,
        id: String,
        rows: u64,
        columns: u64,
    },
    Update {
        id: String,
        name: Option<String>,
        rows: Option<u64>,
        columns: Option<u64>,
    },
    Remove(String),
    Select(String),
}
fn change_tab(doc: &mut Value, action: TabAction) -> anyhow::Result<()> {
    match action {
        TabAction::Add {
            name,
            id,
            rows,
            columns,
        } => {
            ensure!(
                (1..=200).contains(&rows) && (1..=52).contains(&columns),
                "tab dimensions must be 1–200 rows and 1–52 columns"
            );
            let tabs = array(doc, "tabs")?;
            ensure!(
                tabs.len() < 20 && !tabs.iter().any(|t| t["id"] == id),
                "tab id must be unique; a sheet supports at most 20 tabs"
            );
            tabs.push(json!({"id":id,"name":name,"rows":rows,"columns":columns,"cells":{}}));
            doc["active_tab"] = json!(id);
        }
        TabAction::Update {
            id,
            name,
            rows,
            columns,
        } => {
            let t = tab(doc, &id)?;
            if let Some(v) = name {
                t["name"] = json!(v)
            }
            if let Some(v) = rows {
                t["rows"] = json!(v)
            }
            if let Some(v) = columns {
                t["columns"] = json!(v)
            }
            ensure!(
                (1..=200).contains(&t["rows"].as_u64().unwrap_or(0))
                    && (1..=52).contains(&t["columns"].as_u64().unwrap_or(0)),
                "tab dimensions are out of bounds"
            );
            for key in t["cells"].as_object().context("invalid cells")?.keys() {
                in_tab(t, key)
                    .context("resize would discard cells; clear them explicitly first")?;
            }
        }
        TabAction::Remove(id) => {
            ensure!(array(doc, "tabs")?.len() > 1, "cannot delete the last tab");
            remove(doc, "tabs", &id)?;
            if doc["active_tab"] == id {
                doc["active_tab"] = doc["tabs"][0]["id"].clone()
            }
        }
        TabAction::Select(id) => {
            tab(doc, &id)?;
            doc["active_tab"] = json!(id)
        }
    }
    Ok(())
}

fn js_space(c: char) -> bool {
    matches!(c, '\u{9}'..='\u{d}'|'\u{20}'|'\u{a0}'|'\u{1680}'|'\u{2000}'..='\u{200a}'|'\u{2028}'|'\u{2029}'|'\u{202f}'|'\u{205f}'|'\u{3000}'|'\u{feff}')
}
fn safe_csv(text: &str) -> String {
    if text
        .chars()
        .find(|c| !js_space(*c))
        .is_some_and(|c| matches!(c, '=' | '+' | '-' | '@'))
    {
        format!("'{text}")
    } else {
        text.into()
    }
}
fn parse_csv(text: &str) -> anyhow::Result<Vec<Vec<String>>> {
    ensure!(text.len() <= LIMIT, "CSV exceeds 512 KiB");
    let mut chars = text.chars().peekable();
    let mut rows = vec![];
    let mut row = vec![];
    let mut field = String::new();
    let mut quoted = false;
    let mut after = false;
    let mut ended = false;
    while let Some(c) = chars.next() {
        ended = false;
        if quoted {
            if c == '"' {
                if chars.peek() == Some(&'"') {
                    field.push('"');
                    chars.next();
                } else {
                    quoted = false;
                    after = true
                }
            } else {
                field.push(c)
            };
            continue;
        }
        ensure!(
            !after || matches!(c, ',' | '\r' | '\n'),
            "unexpected text after quoted CSV field"
        );
        match c {
            '"' => {
                ensure!(field.is_empty() && !after, "unexpected quote in CSV field");
                quoted = true
            }
            ',' => {
                row.push(std::mem::take(&mut field));
                after = false
            }
            '\r' | '\n' => {
                if c == '\r' && chars.peek() == Some(&'\n') {
                    chars.next();
                }
                row.push(std::mem::take(&mut field));
                rows.push(std::mem::take(&mut row));
                after = false;
                ended = true
            }
            _ => field.push(c),
        }
        ensure!(
            rows.len() <= 200 && row.len() <= 52,
            "CSV exceeds 200 rows or 52 columns"
        );
    }
    ensure!(!quoted, "unclosed quoted CSV field");
    if !ended {
        row.push(field);
        rows.push(row)
    }
    ensure!(rows.len() <= 200, "CSV exceeds 200 rows");
    for row in &rows {
        ensure!(row.len() <= 52, "CSV exceeds 52 columns");
        for value in row {
            ensure!(
                safe_csv(value).chars().count() <= 4000,
                "CSV cell exceeds 4,000 characters after formula neutralization"
            );
        }
    }
    Ok(rows)
}
fn csv(tab: &Value) -> anyhow::Result<String> {
    let cells = tab["cells"].as_object().context("invalid cells")?;
    let mut last = std::collections::BTreeMap::<usize, usize>::new();
    for (key, cell) in cells {
        in_tab(tab, key)?;
        let text = cell["value"].as_str().context("cell value must be text")?;
        ensure!(
            safe_csv(text).chars().count() <= 4000,
            "CSV cell exceeds 4,000 characters after formula neutralization"
        );
        if !text.is_empty() {
            let (r, c) = coordinate(key)?;
            last.entry(r).and_modify(|v| *v = (*v).max(c)).or_insert(c);
        }
    }
    let mut output = String::new();
    for r in 1..=*last.keys().last().unwrap_or(&1) {
        for c in 1..=*last.get(&r).unwrap_or(&0) {
            if c > 1 {
                output.push(',')
            }
            let text = safe_csv(
                cells
                    .get(&address(r, c))
                    .and_then(|v| v["value"].as_str())
                    .unwrap_or(""),
            );
            if text.contains(['"', ',', '\r', '\n']) {
                output.push('"');
                output.push_str(&text.replace('"', "\"\""));
                output.push('"')
            } else {
                output.push_str(&text)
            }
            ensure!(output.len() <= LIMIT, "CSV exceeds 512 KiB");
        }
        output.push_str("\r\n");
        ensure!(output.len() <= LIMIT, "CSV exceeds 512 KiB");
    }
    Ok(output)
}
fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}
fn svg(doc: &Value) -> anyhow::Result<String> {
    let elements = doc["elements"].as_array().context("missing elements")?;
    let connectors = doc["connectors"].as_array().context("missing connectors")?;
    let n = |v: &Value, k: &str| -> anyhow::Result<f64> {
        v[k].as_f64()
            .filter(|n| n.is_finite())
            .with_context(|| format!("invalid {k}"))
    };
    let s = |v: &Value, k: &str| v[k].as_str().unwrap_or("").to_string();
    let mut minx = 0f64;
    let mut miny = 0f64;
    let mut maxx = 100f64;
    let mut maxy = 100f64;
    for e in elements {
        let x = n(e, "x")?;
        let y = n(e, "y")?;
        minx = minx.min(x);
        miny = miny.min(y);
        maxx = maxx.max(x + n(e, "width")?);
        maxy = maxy.max(y + n(e, "height")?);
    }
    let mut out = format!(
        "<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"{} {} {} {}\">\n",
        minx - 40.,
        miny - 40.,
        maxx - minx + 80.,
        maxy - miny + 80.
    );
    for c in connectors {
        let a = elements
            .iter()
            .find(|e| e["id"] == c["from"])
            .context("connector endpoint missing")?;
        let b = elements
            .iter()
            .find(|e| e["id"] == c["to"])
            .context("connector endpoint missing")?;
        let x1 = n(a, "x")? + n(a, "width")? / 2.;
        let y1 = n(a, "y")? + n(a, "height")? / 2.;
        let x2 = n(b, "x")? + n(b, "width")? / 2.;
        let y2 = n(b, "y")? + n(b, "height")? / 2.;
        out += &format!(
            "<line x1=\"{x1}\" y1=\"{y1}\" x2=\"{x2}\" y2=\"{y2}\" stroke=\"{}\" stroke-width=\"2\"/><text x=\"{}\" y=\"{}\" font-size=\"16\">{}</text>\n",
            escape(&s(c, "color")),
            (x1 + x2) / 2.,
            (y1 + y2) / 2.,
            escape(&s(c, "label"))
        );
    }
    for e in elements {
        let x = n(e, "x")?;
        let y = n(e, "y")?;
        let w = n(e, "width")?;
        let h = n(e, "height")?;
        let color = escape(&s(e, "color"));
        if e["type"] == "ellipse" {
            out += &format!(
                "<ellipse cx=\"{}\" cy=\"{}\" rx=\"{}\" ry=\"{}\" fill=\"{color}\"/>",
                x + w / 2.,
                y + h / 2.,
                w / 2.,
                h / 2.
            )
        } else {
            out += &format!(
                "<rect x=\"{x}\" y=\"{y}\" width=\"{w}\" height=\"{h}\" fill=\"{color}\"/>"
            )
        };
        out += &format!(
            "<text x=\"{}\" y=\"{}\" font-size=\"16\">{}</text>\n",
            x + 12.,
            y + 24.,
            escape(&s(e, "text"))
        );
    }
    out += "</svg>\n";
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn coordinates_reject_aliases_and_out_of_bounds() {
        for bad in [
            "A01",
            "A0",
            "a1",
            "A 1",
            "AZ201",
            "BA1",
            "A999999999999",
            "💡1",
            "",
        ] {
            assert!(coordinate(bad).is_err(), "{bad}")
        }
        assert_eq!(coordinate("AZ200").unwrap(), (200, 52));
    }
    #[test]
    fn csv_matches_scalar_and_crlf_contract() {
        assert_eq!(
            parse_csv("a,\"b\r\nc\"\r\n").unwrap(),
            vec![vec!["a", "b\r\nc"]]
        );
        assert_eq!(safe_csv("=\u{301}x"), "'=\u{301}x");
        assert_eq!(safe_csv("\u{feff}@x"), "'\u{feff}@x");
        assert_eq!(safe_csv("\u{85}=x"), "\u{85}=x");
        for bad in ["\"x", "\"x\"bad", "x\"y"] {
            assert!(parse_csv(bad).is_err())
        }
        assert!(parse_csv(&format!("={}", "x".repeat(3999))).is_err());
    }
    #[test]
    fn export_rejects_dropped_cells_and_quotes_multiline() {
        let mut t =
            json!({"rows":2,"columns":2,"cells":{"A1":{"value":"a\r\nb"},"B2":{"value":"=2"}}});
        assert_eq!(csv(&t).unwrap(), "\"a\r\nb\"\r\n,'=2\r\n");
        t["cells"]["C1"] = json!({"value":"lost"});
        assert!(csv(&t).is_err());
    }
    #[test]
    fn clear_and_resize_preserve_other_cells() {
        let mut doc = json!({"active_tab":"t","tabs":[{"id":"t","rows":2,"columns":2,"cells":{"B2":{"value":"x","format":{"bold":true}}}}]});
        assert!(
            change_tab(
                &mut doc,
                TabAction::Update {
                    id: "t".into(),
                    name: None,
                    rows: Some(1),
                    columns: None
                }
            )
            .is_err()
        );
        doc["tabs"][0]["rows"] = json!(2);
        cell(tab(&mut doc, "t").unwrap(), "B2", "new".into(), None).unwrap();
        assert_eq!(doc["tabs"][0]["cells"]["B2"]["format"]["bold"], true);
        assert!(change_tab(&mut doc, TabAction::Remove("t".into())).is_err());
    }
    #[test]
    fn svg_never_interprets_text_as_markup() {
        let doc = json!({"elements":[{"id":"a","type":"note","x":-10,"y":2,"width":20,"height":20,"color":"#ffffff","text":"<script>\"&"}],"connectors":[]});
        let text = svg(&doc).unwrap();
        assert!(!text.contains("<script>"));
        assert!(text.contains("&lt;script&gt;&quot;&amp;"));
    }
    #[test]
    fn csv_rejects_excessive_output() {
        let cells: serde_json::Map<String, Value> = (1..=150)
            .map(|r| (address(r, 1), json!({"value":"x".repeat(4000)})))
            .collect();
        assert!(csv(&json!({"rows":200,"columns":1,"cells":cells})).is_err());
    }
}
