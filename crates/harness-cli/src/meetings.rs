//! Owner-scoped meeting management; pairing secrets require an explicit flag.
use std::{io::{IsTerminal,Write}, path::PathBuf, time::Duration};
use anyhow::{Context,bail};
use clap::{Args,Subcommand};
use reqwest::Method;
use serde_json::{Value,json};
use crate::{client::Client,lifeos::Body};

#[derive(Args)]
pub struct Edit {
    #[command(flatten)] input: Body,
    #[arg(long)] title: Option<String>,
    #[arg(long,conflicts_with="clear_url")] meet_url: Option<String>,
    #[arg(long)] clear_url: bool,
    #[arg(long)] notes: Option<String>,
    #[arg(long)] action_items: Option<String>,
    /// Required when changing notes or action items. Never inferred or retried.
    #[arg(long)] expected_notes_revision: Option<i64>,
}
impl Edit {
    fn body(&self)->anyhow::Result<Value>{
        let mut b=self.input.read()?;
        for(k,v)in[("title",&self.title),("meet_url",&self.meet_url),("notes",&self.notes),("action_items",&self.action_items)]{if let Some(v)=v{b[k]=json!(v);}}
        if self.clear_url {b["meet_url"]=Value::Null;}
        if let Some(r)=self.expected_notes_revision{b["expected_notes_revision"]=json!(r);}
        Ok(b)
    }
}
#[derive(Subcommand)]
pub enum MeetingCommand {
    /// List meetings.
    List { #[arg(long,default_value_t=100)] limit: u16 },
    /// Add a meeting.
    Create { #[command(flatten)] input: Body, #[arg(long)] title: Option<String>, #[arg(long)] meet_url: Option<String> },
    /// Show a meeting.
    Get { id: String },
    /// Change a meeting's title or link.
    Update { id: String, #[command(flatten)] fields: Edit },
    /// Edit a meeting's notes and action items.
    ///
    /// Edit notes/action items with a required expected revision (body/file/stdin supported).
    Notes { id: String, #[command(flatten)] fields: Edit },
    /// Start capturing a meeting you have joined in the browser.
    ///
    /// Start capture for an already joined browser meeting. Only --pairing reveals the new token.
    Start { id: String, #[arg(long)] pairing: bool },
    /// Stop capturing.
    Stop { id: String },
    /// Revoke the capture companion's access.
    Revoke { id: String },
    /// Delete a meeting.
    Delete { id: String, #[arg(long)] yes: bool },
    /// Show the transcript.
    Transcript { id: String, #[arg(long,default_value_t=0)] after: u64, #[arg(long,default_value_t=200)] limit: u16 },
    /// Write notes from the transcript with a model.
    ///
    /// Explicit model generation; stale sources are returned without overwriting notes.
    GenerateNotes { id: String, #[arg(long)] expected_notes_revision: i64, #[arg(long)] model: Option<String> },
    /// Save the meeting as Markdown, text or JSON.
    ///
    /// Write only to this requested path; existing files are protected unless --overwrite is set.
    Export { id: String, #[arg(long,value_parser=["markdown","text","json"],default_value="markdown")] format: String, #[arg(long)] output: PathBuf, #[arg(long)] overwrite: bool },
    /// Suggested artifact changes from a meeting.
    Proposal { #[command(subcommand)] command: ProposalCommand },
}
#[derive(Subcommand)]
pub enum ProposalCommand {
    /// List suggested changes.
    List { meeting: String },
    /// Show one suggested change.
    Get { meeting: String, proposal: String },
    /// Generate a suggested change to review.
    ///
    /// Generate a reviewable preview, never apply it. Use the printed request ID to cancel from another terminal.
    Generate {
        meeting: String, #[command(flatten)] input: Body,
        #[arg(long)] request_id: Option<String>,
        #[arg(long)] expected_transcript_revision: Option<i64>, #[arg(long)] expected_notes_revision: Option<i64>,
        #[arg(long)] target_id: Option<String>, #[arg(long)] expected_target_revision: Option<i64>,
        #[arg(long,value_parser=["whiteboard","sheet","dashboard"])] kind: Option<String>,
        #[arg(long)] title: Option<String>, #[arg(long)] model: Option<String>,
    },
    /// Apply a suggested change you reviewed.
    ///
    /// Apply exactly the hash reviewed with proposal get. Conflicts never retry.
    Apply { meeting: String, proposal: String, #[command(flatten)] input: Body, #[arg(long)] content_hash: Option<String>, #[arg(long)] yes: bool },
    /// Discard a suggested change.
    ///
    /// Discard a preview or cancel an in-flight/queued generation.
    Discard { meeting: String, proposal: String, #[arg(long)] yes: bool },
}
fn id(value:&str)->anyhow::Result<String>{Ok(uuid::Uuid::parse_str(value).context("use the full UUID")?.to_string())}
fn path(value:&str)->anyhow::Result<String>{Ok(format!("/v1/meetings/{}",id(value)?))}
fn confirm(message:&str,yes:bool)->anyhow::Result<()>{
    if yes{return Ok(());}
    if !std::io::stdin().is_terminal(){bail!("{message} Pass --yes after reviewing.");}
    eprint!("{message} [y/N] ");std::io::stderr().flush()?;let mut answer=String::new();std::io::stdin().read_line(&mut answer)?;
    if !matches!(answer.trim().to_lowercase().as_str(),"y"|"yes"){bail!("cancelled");}Ok(())
}
pub async fn run(c:&Client,cmd:MeetingCommand,machine:bool)->anyhow::Result<()>{
    let result=match cmd {
        MeetingCommand::List{limit}=>c.get(&format!("/v1/meetings?limit={limit}")).await?,
        MeetingCommand::Create{input,title,meet_url}=>{let mut b=input.read()?;if let Some(v)=title{b["title"]=json!(v);}if let Some(v)=meet_url{b["meet_url"]=json!(v);}c.post("/v1/meetings",&b).await?},
        MeetingCommand::Get{id:meeting}=>c.get(&path(&meeting)?).await?,
        MeetingCommand::Update{id:meeting,fields}|MeetingCommand::Notes{id:meeting,fields}=>c.call(Method::PATCH,&path(&meeting)?,Some(&fields.body()?)).await?,
        MeetingCommand::Start{id:meeting,pairing}=>{
            let mut v=c.post(&format!("{}/start",path(&meeting)?),&json!({})).await?;
            if pairing {json!({"server":c.base,"meeting_id":v["meeting_id"],"capture_token":v["capture_token"],"expires_at":v["expires_at"]})}
            else {v.as_object_mut().context("invalid start response")?.remove("capture_token");eprintln!("Capture enabled. Pairing token omitted; use start --pairing to explicitly issue and display a new grant.");v}
        },
        MeetingCommand::Stop{id:meeting}|MeetingCommand::Revoke{id:meeting}=>c.post(&format!("{}/stop",path(&meeting)?),&json!({})).await?,
        MeetingCommand::Delete{id:meeting,yes}=>{confirm("Delete this meeting, captions and proposals?",yes)?;c.delete(&path(&meeting)?,None).await?},
        MeetingCommand::Transcript{id:meeting,after,limit}=>c.get(&format!("{}/segments?after={after}&limit={limit}",path(&meeting)?)).await?,
        MeetingCommand::GenerateNotes{id:meeting,expected_notes_revision,model}=>c.call_timeout(Method::POST,&format!("{}/generate-notes",path(&meeting)?),Some(&json!({"expected_notes_revision":expected_notes_revision,"model":model})),Duration::from_secs(95)).await?,
        MeetingCommand::Export{id:meeting,format,output,overwrite}=>{
            if output.exists()&&!overwrite{bail!("{} already exists; use --overwrite explicitly",output.display());}
            // The bounded transcript/speakers can expand sixfold when JSON escapes control characters.
            let bytes=c.download(&format!("{}/export?format={format}",path(&meeting)?),32*1024*1024).await?;
            let mut f=std::fs::OpenOptions::new().write(true).create_new(!overwrite).create(overwrite).truncate(overwrite).open(&output).with_context(||format!("cannot write {}",output.display()))?;
            f.write_all(&bytes)?;json!({"path":output,"bytes":bytes.len(),"format":format})
        },
        MeetingCommand::Proposal{command}=>match command {
            ProposalCommand::List{meeting}=>c.get(&format!("{}/proposals",path(&meeting)?)).await?,
            ProposalCommand::Get{meeting,proposal}=>c.get(&format!("{}/proposals/{}",path(&meeting)?,id(&proposal)?)).await?,
            ProposalCommand::Discard{meeting,proposal,yes}=>{confirm("Discard this proposal and cancel any generation?",yes)?;c.delete(&format!("{}/proposals/{}",path(&meeting)?,id(&proposal)?),None).await?},
            ProposalCommand::Apply{meeting,proposal,input,content_hash,yes}=>{
                let mut b=input.read()?;if let Some(hash)=content_hash{b["content_hash"]=json!(hash);}
                if !b["content_hash"].is_string(){bail!("supply the exact --content-hash from the reviewed preview");}
                confirm("Apply the exact reviewed proposal to its artifact?",yes)?;
                c.post(&format!("{}/proposals/{}/apply",path(&meeting)?,id(&proposal)?),&b).await?
            },
            ProposalCommand::Generate{meeting,input,request_id,expected_transcript_revision,expected_notes_revision,target_id,expected_target_revision,kind,title,model}=>{
                let mut b=input.read()?;
                if let Some(v)=request_id{b["id"]=json!(id(&v)?);}else if b.get("id").is_none(){b["id"]=json!(uuid::Uuid::new_v4().to_string());}
                for(k,v)in[("expected_transcript_revision",expected_transcript_revision),("expected_notes_revision",expected_notes_revision),("expected_target_revision",expected_target_revision)]{if let Some(v)=v{b[k]=json!(v);}}
                for(k,v)in[("target_id",target_id),("kind",kind),("title",title),("model",model)]{if let Some(v)=v{b[k]=json!(v);}}
                let proposal_id=id(b["id"].as_str().context("proposal id must be a UUID string")?)?;
                let endpoint=format!("{}/proposals",path(&meeting)?);
                eprintln!("Proposal request {proposal_id}. Ctrl+C cancels; another terminal can use: meeting proposal discard {meeting} {proposal_id} --yes");
                tokio::select! {
                    result=c.call_timeout(Method::POST,&endpoint,Some(&b),Duration::from_secs(95))=>result?,
                    _=tokio::signal::ctrl_c()=>{
                        c.delete(&format!("{endpoint}/{proposal_id}"),None).await.context("interrupted; cancellation failed, use proposal discard with the request ID")?;
                        bail!("proposal generation cancelled");
                    },
                }
            },
        },
    };
    if machine{println!("{}",serde_json::to_string(&result)?);}else{crate::output::human(&result);}Ok(())
}
