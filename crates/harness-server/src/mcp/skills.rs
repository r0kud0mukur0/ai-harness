use std::time::Duration;

use anyhow::{Context, anyhow, bail};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use rmcp::model::{
    GetSkillRequestParams, PaginatedRequestParams, ReadResourceRequestParams, ReadResourceResponse,
    ResourceContents, Skill, SkillResources,
};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{AppState, db};

use super::{SERVER_COLS, ServerRow};

const MAX_PAGE: i64 = 50;
const MAX_RESOURCES: usize = 64;
const MAX_RESOURCE_BYTES: u64 = 256 * 1024;
const MAX_MANIFEST_BYTES: u64 = 1024 * 1024;
const IO_TIMEOUT: Duration = Duration::from_secs(30);

pub async fn server(st: &AppState, owner: Uuid, id: Uuid) -> Result<ServerRow, sqlx::Error> {
    let mut tx = db::tenant_tx(&st.db, owner).await?;
    let row = sqlx::query_as(&format!(
        "SELECT {SERVER_COLS} FROM mcp_servers WHERE id = $1"
    ))
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?;
    tx.commit().await?;
    row.ok_or(sqlx::Error::RowNotFound)
}

pub fn origin(server: &ServerRow) -> Value {
    json!({
        "kind": "remote_mcp",
        "server_id": server.id,
        "name": server.name,
        "transport": server.transport,
        "scope": if server.owner_id.is_none() { "global" } else { "mine" },
    })
}

/// List one page of MCP skills.
///
/// The provider page is indivisible: every entry of a complete page is returned
/// in full. `limit` is accepted for backwards compatibility with existing
/// callers but no longer truncates the page; the page size is `MAX_PAGE` (50)
/// entries, and a page larger than that is rejected with an error.
pub async fn list(
    st: &AppState,
    owner: Uuid,
    server: &ServerRow,
    cursor: Option<String>,
    _limit: Option<i64>,
) -> anyhow::Result<Value> {
    let conn = super::connection(st, owner, server).await?;
    if !conn
        .svc
        .peer_info()
        .is_some_and(|info| info.capabilities.supports_skills())
    {
        return Ok(
            json!({ "supported": false, "status": "unsupported", "data": [], "next_cursor": null, "origin": origin(server), "untrusted": true, "authority": "external_untrusted_guidance" }),
        );
    }
    let params = Some(PaginatedRequestParams::default().with_cursor(cursor));
    let page = tokio::time::timeout(IO_TIMEOUT, conn.svc.list_skills(params))
        .await
        .map_err(|_| anyhow!("listing MCP skills timed out"))??;
    rmcp::model::validate_skills(&page.skills)
        .map_err(|e| anyhow!("invalid MCP skill manifest: {e}"))?;
    let skills = page_summaries(&page.skills)?;
    Ok(json!({
        "supported": true,
        "status": "supported",
        "data": skills,
        "next_cursor": page.next_cursor,
        "origin": origin(server),
        "untrusted": true,
        "authority": "external_untrusted_guidance",
    }))
}

/// Validate a complete provider page and summarize every entry without dropping any.
fn page_summaries(skills: &[Skill]) -> anyhow::Result<Vec<Value>> {
    if skills.len() as i64 > MAX_PAGE {
        bail!(
            "MCP skill page has {} entries, exceeding the {MAX_PAGE}-entry page size",
            skills.len()
        );
    }
    let mut summaries = Vec::with_capacity(skills.len());
    for skill in skills {
        validate_manifest(skill)?;
        summaries.push(summary(skill));
    }
    Ok(summaries)
}

fn validate_manifest(skill: &Skill) -> anyhow::Result<()> {
    skill
        .validate()
        .map_err(|e| anyhow!("invalid MCP skill manifest: {e}"))?;
    if skill.uri.len() > 2_048 || skill.frontmatter.description.chars().count() > 2_000 {
        bail!("skill URI or description exceeds the supported bound");
    }
    let SkillResources::Files(files) = &skill.resources else {
        return Ok(());
    };
    if files.len() > MAX_RESOURCES {
        bail!("skill manifest has more than {MAX_RESOURCES} resources");
    }
    let mut total = 0u64;
    for file in files {
        if file.uri.len() > 2_048 || file.size > MAX_RESOURCE_BYTES {
            bail!(
                "skill resource {} exceeds the {MAX_RESOURCE_BYTES}-byte bound",
                file.uri
            );
        }
        total = total
            .checked_add(file.size)
            .context("skill manifest size overflow")?;
    }
    if total > MAX_MANIFEST_BYTES {
        bail!("skill manifest exceeds the {MAX_MANIFEST_BYTES}-byte total bound");
    }
    Ok(())
}

fn summary(skill: &Skill) -> Value {
    let resources = match &skill.resources {
        SkillResources::Files(files) => json!(
            files
                .iter()
                .map(|file| json!({ "uri": file.uri, "digest": file.digest, "size": file.size }))
                .collect::<Vec<_>>()
        ),
        SkillResources::Dynamic => Value::Null,
        _ => Value::Null,
    };
    json!({
        "uri": skill.uri,
        "name": skill.frontmatter.name,
        "description": skill.frontmatter.description,
        "resources": resources,
        "dynamic": matches!(skill.resources, SkillResources::Dynamic),
    })
}

/// Fetch one manifest entry and verify exactly the bytes described by that entry.
pub async fn load(
    st: &AppState,
    owner: Uuid,
    server: &ServerRow,
    uri: &str,
    resource: Option<&str>,
) -> anyhow::Result<Value> {
    if uri.is_empty() || uri.len() > 2_048 || resource.is_some_and(|r| r.len() > 2_048) {
        bail!("invalid skill resource URI");
    }
    let conn = super::connection(st, owner, server).await?;
    if !conn
        .svc
        .peer_info()
        .is_some_and(|info| info.capabilities.supports_skills())
    {
        bail!("MCP skills are unsupported by this server");
    }
    let result = tokio::time::timeout(
        IO_TIMEOUT,
        conn.svc.get_skill(GetSkillRequestParams::new(uri)),
    )
    .await
    .map_err(|_| anyhow!("reading MCP skill manifest timed out"))??;
    let skill = result.skill;
    if skill.uri != uri {
        bail!("server returned a different skill manifest");
    }
    validate_manifest(&skill)?;
    let SkillResources::Files(files) = &skill.resources else {
        bail!("MCP skill content is unsupported without a static digest/size manifest");
    };
    let selected = resource.unwrap_or(uri);
    let entry = files
        .iter()
        .find(|file| file.uri == selected)
        .context("the selected resource is not in this skill manifest")?;
    let read = tokio::time::timeout(
        IO_TIMEOUT,
        conn.svc
            .read_resource_once(ReadResourceRequestParams::new(selected)),
    )
    .await
    .map_err(|_| anyhow!("reading MCP skill resource timed out"))??;
    let ReadResourceResponse::Complete(read) = read else {
        bail!("skill resource reads with intermediate input are unsupported");
    };
    if read.contents.len() != 1 {
        bail!("skill resource must return exactly one content item");
    }
    let bytes = match &read.contents[0] {
        ResourceContents::TextResourceContents {
            uri: returned,
            text,
            ..
        } => {
            if returned != selected {
                bail!("server returned a different skill resource");
            }
            if text.len() as u64 > MAX_RESOURCE_BYTES {
                bail!("skill resource exceeds the byte bound");
            }
            text.as_bytes().to_vec()
        }
        ResourceContents::BlobResourceContents {
            uri: returned,
            blob,
            ..
        } => {
            if returned != selected {
                bail!("server returned a different skill resource");
            }
            if blob.len() > ((MAX_RESOURCE_BYTES as usize + 2) / 3) * 4 + 8 {
                bail!("encoded skill resource exceeds the byte bound");
            }
            STANDARD
                .decode(blob)
                .context("skill resource blob is not valid base64")?
        }
        _ => bail!("unsupported skill resource content"),
    };
    entry
        .verify(&bytes)
        .map_err(|e| anyhow!("MCP skill integrity check failed: {e}"))?;
    let text = String::from_utf8(bytes).context("skill resource is not UTF-8 text")?;
    Ok(json!({
        "skill": summary(&skill),
        "resource": { "uri": entry.uri, "digest": entry.digest, "size": entry.size },
        "content": text,
        "origin": origin(server),
        "untrusted": true,
        "authority": "external_untrusted_guidance",
    }))
}

#[cfg(test)]
mod tests {
    use rmcp::model::{SkillFrontmatter, SkillResource};

    use super::*;

    #[test]
    fn manifest_entry_detects_tampering_and_oversize() {
        let entry = SkillResource::from_bytes("skill://acme/demo/SKILL.md", b"expected");
        assert!(entry.verify(b"expected").is_ok());
        assert!(entry.verify(b"tampered").is_err());
        let skill = Skill::new(
            "skill://acme/demo/SKILL.md",
            SkillFrontmatter::new("demo", "Demo"),
            SkillResources::Files(vec![SkillResource::new(
                "skill://acme/demo/SKILL.md",
                entry.digest,
                MAX_RESOURCE_BYTES + 1,
            )]),
        );
        assert!(validate_manifest(&skill).is_err());
    }

    fn page(count: usize) -> Vec<Skill> {
        (0..count)
            .map(|i| {
                Skill::new(
                    format!("skill://acme/demo{i}/SKILL.md"),
                    SkillFrontmatter::new(format!("demo{i}"), "Demo"),
                    SkillResources::Files(vec![SkillResource::from_bytes(
                        format!("skill://acme/demo{i}/SKILL.md"),
                        b"expected",
                    )]),
                )
            })
            .collect()
    }

    #[test]
    fn page_summaries_returns_full_page_without_truncation() {
        let summaries = page_summaries(&page(30)).unwrap();
        assert_eq!(summaries.len(), 30);
        assert_eq!(summaries[29]["uri"], "skill://acme/demo29/SKILL.md");
    }

    #[test]
    fn page_summaries_accepts_exactly_max_page() {
        assert_eq!(
            page_summaries(&page(MAX_PAGE as usize)).unwrap().len(),
            MAX_PAGE as usize
        );
    }

    #[test]
    fn page_summaries_rejects_oversized_page() {
        assert!(page_summaries(&page(MAX_PAGE as usize + 1)).is_err());
    }
}
