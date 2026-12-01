use std::collections::HashSet;

use axum::{
    Json,
    extract::{Path, State},
    http::StatusCode,
};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sqlx::FromRow;
use uuid::Uuid;

use crate::{
    AppState,
    accounts::{self, User},
    auth::AuthUser,
    db::{self, Tx, new_id},
    error::{ApiError, ApiResult},
};

const MAX_DOCUMENT_BYTES: usize = 512 * 1024;
const MAX_ROWS: i64 = 200;
const MAX_COLUMNS: i64 = 52;

#[derive(Debug, Serialize, FromRow)]
pub struct Artifact {
    pub id: Uuid,
    pub owner_id: Uuid,
    pub kind: String,
    pub title: String,
    pub revision: i64,
    pub document: Option<Value>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub access: String,
    pub can_edit: bool,
    /// Chat the artifact was made in (owner-visible only; cleared when the chat is deleted).
    pub conversation_id: Option<Uuid>,
    /// Project the artifact belongs to.
    pub project_id: Option<Uuid>,
}

/// Where a new artifact belongs. A chat inside a project also sets the project.
#[derive(Debug, Default, Clone, Copy, Deserialize)]
pub struct ArtifactScope {
    pub conversation_id: Option<Uuid>,
    pub project_id: Option<Uuid>,
}

#[derive(Debug, Serialize, FromRow)]
pub struct Revision {
    pub revision: i64,
    pub actor_id: Option<Uuid>,
    pub actor_email: String,
    pub document: Value,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Serialize, FromRow)]
pub struct Member {
    pub user_id: Uuid,
    pub email: String,
    pub name: String,
    pub role: String,
    pub created_at: DateTime<Utc>,
}

pub fn default_document(kind: &str) -> Value {
    match kind {
        "whiteboard" => json!({ "elements": [], "connectors": [] }),
        "sheet" => {
            json!({ "tabs": [{ "id": "tab-1", "name": "Sheet 1", "rows": 12, "columns": 8, "cells": {} }], "active_tab": "tab-1" })
        }
        "dashboard" => json!({ "charts": [] }),
        _ => unreachable!(),
    }
}

fn require_object(value: &Value) -> Result<&Map<String, Value>, String> {
    value
        .as_object()
        .ok_or_else(|| "document must be an object".into())
}

fn only_keys(object: &Map<String, Value>, allowed: &[&str]) -> Result<(), String> {
    if let Some(key) = object.keys().find(|key| !allowed.contains(&key.as_str())) {
        return Err(format!("unknown field {key:?}"));
    }
    Ok(())
}

fn required_string(object: &Map<String, Value>, key: &str, max: usize) -> Result<String, String> {
    let value = object
        .get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| format!("{key} must be a string"))?;
    if value.chars().count() > max {
        return Err(format!("{key} is too long"));
    }
    Ok(value.to_string())
}

fn required_id(object: &Map<String, Value>, key: &str) -> Result<String, String> {
    let id = required_string(object, key, 80)?;
    if id.is_empty()
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err(format!(
            "{key} must contain only letters, numbers, dashes or underscores"
        ));
    }
    Ok(id)
}

fn finite_number(
    object: &Map<String, Value>,
    key: &str,
    min: f64,
    max: f64,
) -> Result<f64, String> {
    let value = object
        .get(key)
        .and_then(Value::as_f64)
        .ok_or_else(|| format!("{key} must be a number"))?;
    if !value.is_finite() || value < min || value > max {
        return Err(format!("{key} is outside its allowed range"));
    }
    Ok(value)
}

fn color(object: &Map<String, Value>, key: &str) -> Result<(), String> {
    let value = required_string(object, key, 7)?;
    if value.len() != 7
        || !value.starts_with('#')
        || !value[1..].bytes().all(|b| b.is_ascii_hexdigit())
    {
        return Err(format!("{key} must be a six-digit hex color"));
    }
    Ok(())
}

fn integer(object: &Map<String, Value>, key: &str, min: i64, max: i64) -> Result<i64, String> {
    let value = object
        .get(key)
        .and_then(Value::as_i64)
        .ok_or_else(|| format!("{key} must be an integer"))?;
    if value < min || value > max {
        return Err(format!("{key} must be between {min} and {max}"));
    }
    Ok(value)
}

pub(crate) fn coordinate(coordinate: &str) -> Result<(i64, i64), String> {
    let split = coordinate
        .find(|c: char| c.is_ascii_digit())
        .unwrap_or(coordinate.len());
    let (letters, digits) = coordinate.split_at(split);
    if letters.is_empty()
        || letters.len() > 2
        || !letters.bytes().all(|b| b.is_ascii_uppercase())
        || digits.is_empty()
        || digits.len() > 3
        || digits.starts_with('0')
    {
        return Err(format!("invalid cell coordinate {coordinate:?}"));
    }
    let column = letters
        .bytes()
        .fold(0_i64, |n, b| n * 26 + i64::from(b - b'A' + 1));
    let row = digits
        .parse::<i64>()
        .map_err(|_| format!("invalid cell coordinate {coordinate:?}"))?;
    if row < 1 || row > MAX_ROWS || column < 1 || column > MAX_COLUMNS {
        return Err(format!("cell coordinate {coordinate:?} is out of bounds"));
    }
    Ok((row, column))
}

struct FormulaParser<'a> {
    source: &'a [u8],
    position: usize,
}

pub(crate) fn formula_whitespace(source: &[u8], position: &mut usize) {
    while let Some(c) = std::str::from_utf8(&source[*position..])
        .ok()
        .and_then(|s| s.chars().next())
    {
        // ECMAScript WhiteSpace + LineTerminator, matching the web parser's \s.
        if formula_space(c) {
            *position += c.len_utf8();
        } else {
            break;
        }
    }
}

pub(crate) fn formula_space(c: char) -> bool {
    (c.is_whitespace() && c != '\u{0085}') || c == '\u{feff}'
}

impl<'a> FormulaParser<'a> {
    fn new(source: &'a str) -> Self {
        Self {
            source: source.as_bytes(),
            position: 0,
        }
    }

    fn whitespace(&mut self) {
        formula_whitespace(self.source, &mut self.position);
    }

    fn eat(&mut self, byte: u8) -> bool {
        self.whitespace();
        if self.source.get(self.position) == Some(&byte) {
            self.position += 1;
            true
        } else {
            false
        }
    }

    fn parse(mut self) -> Result<(), String> {
        self.expression()?;
        self.whitespace();
        if self.position != self.source.len() {
            return Err("unexpected formula input".into());
        }
        Ok(())
    }

    fn expression(&mut self) -> Result<(), String> {
        self.term()?;
        loop {
            if self.eat(b'+') || self.eat(b'-') {
                self.term()?;
            } else {
                return Ok(());
            }
        }
    }

    fn term(&mut self) -> Result<(), String> {
        self.factor()?;
        loop {
            if self.eat(b'*') || self.eat(b'/') {
                self.factor()?;
            } else {
                return Ok(());
            }
        }
    }

    fn factor(&mut self) -> Result<(), String> {
        if self.eat(b'+') || self.eat(b'-') {
            return self.factor();
        }
        self.primary()
    }

    fn primary(&mut self) -> Result<(), String> {
        self.whitespace();
        if self.eat(b'(') {
            self.expression()?;
            if !self.eat(b')') {
                return Err("missing closing parenthesis".into());
            }
            return Ok(());
        }
        match self.source.get(self.position).copied() {
            Some(b'0'..=b'9' | b'.') => self.number(),
            Some(b'A'..=b'Z') => self.reference_or_function(),
            _ => Err("expected a number, cell reference, function or parenthesis".into()),
        }
    }

    fn number(&mut self) -> Result<(), String> {
        let start = self.position;
        let mut dots = 0;
        while let Some(byte @ (b'0'..=b'9' | b'.')) = self.source.get(self.position).copied() {
            if byte == b'.' {
                dots += 1;
            }
            self.position += 1;
        }
        if dots > 1 || start == self.position {
            return Err("invalid number".into());
        }
        if matches!(self.source.get(self.position).copied(), Some(b'e' | b'E')) {
            self.position += 1;
            if matches!(self.source.get(self.position).copied(), Some(b'+' | b'-')) {
                self.position += 1;
            }
            let exponent = self.position;
            while self
                .source
                .get(self.position)
                .is_some_and(u8::is_ascii_digit)
            {
                self.position += 1;
            }
            if exponent == self.position {
                return Err("invalid number exponent".into());
            }
        }
        let number = std::str::from_utf8(&self.source[start..self.position]).unwrap_or("");
        if !number
            .parse::<f64>()
            .map(|n| n.is_finite())
            .unwrap_or(false)
        {
            return Err("invalid finite number".into());
        }
        Ok(())
    }

    fn identifier(&mut self) -> String {
        self.whitespace();
        let start = self.position;
        while self
            .source
            .get(self.position)
            .is_some_and(u8::is_ascii_uppercase)
        {
            self.position += 1;
        }
        String::from_utf8_lossy(&self.source[start..self.position]).into_owned()
    }

    fn reference(&mut self) -> Result<(i64, i64), String> {
        let letters = self.identifier();
        if letters.is_empty() || letters.len() > 2 {
            return Err("invalid cell reference".into());
        }
        self.whitespace();
        let start = self.position;
        while self
            .source
            .get(self.position)
            .is_some_and(u8::is_ascii_digit)
        {
            self.position += 1;
        }
        if start == self.position {
            return Err("cell reference needs a row".into());
        }
        let reference = format!(
            "{}{}",
            letters,
            String::from_utf8_lossy(&self.source[start..self.position])
        );
        coordinate(&reference)
    }

    fn reference_or_function(&mut self) -> Result<(), String> {
        let saved = self.position;
        let name = self.identifier();
        self.whitespace();
        if self.source.get(self.position) == Some(&b'(') {
            if !["SUM", "AVERAGE", "MIN", "MAX"].contains(&name.as_str()) {
                return Err(format!("unknown function {name}"));
            }
            self.position += 1;
            let mut arguments = 0;
            loop {
                if arguments >= 32 {
                    return Err("too many function arguments".into());
                }
                let before = self.position;
                let range = self.reference().and_then(|start| {
                    if self.eat(b':') {
                        let end = self.reference()?;
                        if start.0 > end.0 || start.1 > end.1 {
                            Err("formula range is inverted".into())
                        } else {
                            Ok(())
                        }
                    } else {
                        Err("not a range".into())
                    }
                });
                if range.is_err() {
                    self.position = before;
                    self.expression()?;
                }
                arguments += 1;
                if self.eat(b')') {
                    break;
                }
                if !self.eat(b',') {
                    return Err("expected a comma or closing parenthesis".into());
                }
            }
            return Ok(());
        }
        self.position = saved;
        self.reference().map(|_| ())
    }
}

fn validate_formula(formula: &str) -> Result<(), String> {
    if formula.len() > 512 || formula.len() < 2 {
        return Err("formula length must be between 1 and 512 characters".into());
    }
    FormulaParser::new(&formula[1..]).parse()
}

fn validate_whiteboard(document: &Value) -> Result<(), String> {
    let root = require_object(document)?;
    only_keys(root, &["elements", "connectors"])?;
    let elements = root
        .get("elements")
        .and_then(Value::as_array)
        .ok_or("elements must be an array")?;
    let connectors = root
        .get("connectors")
        .and_then(Value::as_array)
        .ok_or("connectors must be an array")?;
    if elements.len() > 500 || connectors.len() > 500 {
        return Err("whiteboards are limited to 500 elements and 500 connectors".into());
    }
    let mut ids = HashSet::new();
    let mut element_ids = HashSet::new();
    for element in elements {
        let object = require_object(element)?;
        only_keys(
            object,
            &["id", "type", "x", "y", "width", "height", "text", "color"],
        )?;
        let id = required_id(object, "id")?;
        if !ids.insert(id.clone()) {
            return Err(format!("duplicate element id {id}"));
        }
        if !["note", "rectangle", "ellipse"]
            .contains(&required_string(object, "type", 20)?.as_str())
        {
            return Err("unknown whiteboard element type".into());
        }
        finite_number(object, "x", -1_000_000.0, 1_000_000.0)?;
        finite_number(object, "y", -1_000_000.0, 1_000_000.0)?;
        finite_number(object, "width", 1.0, 10_000.0)?;
        finite_number(object, "height", 1.0, 10_000.0)?;
        required_string(object, "text", 4000)?;
        color(object, "color")?;
        element_ids.insert(id);
    }
    for connector in connectors {
        let object = require_object(connector)?;
        only_keys(object, &["id", "from", "to", "label", "color"])?;
        let id = required_id(object, "id")?;
        if !ids.insert(id) {
            return Err("whiteboard ids must be unique".into());
        }
        let from = required_id(object, "from")?;
        let to = required_id(object, "to")?;
        if !element_ids.contains(&from) || !element_ids.contains(&to) {
            return Err("connector references a missing element".into());
        }
        required_string(object, "label", 1000)?;
        color(object, "color")?;
    }
    Ok(())
}

fn validate_sheet(document: &Value) -> Result<(), String> {
    let root = require_object(document)?;
    only_keys(root, &["tabs", "active_tab"])?;
    let tabs = root
        .get("tabs")
        .and_then(Value::as_array)
        .ok_or("tabs must be an array")?;
    if tabs.is_empty() || tabs.len() > 20 {
        return Err("sheets need between 1 and 20 tabs".into());
    }
    let mut ids = HashSet::new();
    let mut cell_count = 0;
    for tab in tabs {
        let object = require_object(tab)?;
        only_keys(object, &["id", "name", "rows", "columns", "cells"])?;
        let id = required_id(object, "id")?;
        if !ids.insert(id) {
            return Err("tab ids must be unique".into());
        }
        let name = required_string(object, "name", 80)?;
        if name.trim().is_empty() {
            return Err("tab names cannot be empty".into());
        }
        let rows = integer(object, "rows", 1, MAX_ROWS)?;
        let columns = integer(object, "columns", 1, MAX_COLUMNS)?;
        let cells = object
            .get("cells")
            .and_then(Value::as_object)
            .ok_or("cells must be an object")?;
        cell_count += cells.len();
        if cell_count > 10_000 {
            return Err("sheets are limited to 10,000 populated cells".into());
        }
        for (cell_coordinate, value) in cells {
            let (row, column) = coordinate(cell_coordinate)?;
            if row > rows || column > columns {
                return Err(format!("cell {cell_coordinate} is outside its tab"));
            }
            let cell = require_object(value)?;
            only_keys(cell, &["value", "format"])?;
            let value = required_string(cell, "value", 4000)?;
            if value.starts_with('=') {
                validate_formula(&value)?;
            }
            if let Some(format) = cell.get("format") {
                let format = require_object(format)?;
                only_keys(format, &["bold", "italic", "color", "background"])?;
                for key in ["bold", "italic"] {
                    if format.get(key).is_some_and(|value| !value.is_boolean()) {
                        return Err(format!("{key} formatting must be boolean"));
                    }
                }
                for key in ["color", "background"] {
                    if format.contains_key(key) {
                        color(format, key)?;
                    }
                }
            }
        }
    }
    let active = required_string(root, "active_tab", 80)?;
    if !ids.contains(&active) {
        return Err("active_tab references a missing tab".into());
    }
    Ok(())
}

fn validate_dashboard(document: &Value) -> Result<(), String> {
    let root = require_object(document)?;
    only_keys(root, &["charts"])?;
    let charts = root
        .get("charts")
        .and_then(Value::as_array)
        .ok_or("charts must be an array")?;
    if charts.len() > 20 {
        return Err("dashboards are limited to 20 charts".into());
    }
    let mut ids = HashSet::new();
    for chart in charts {
        let object = require_object(chart)?;
        only_keys(
            object,
            &["id", "type", "title", "source_id", "tab_id", "range"],
        )?;
        if !ids.insert(required_id(object, "id")?) {
            return Err("chart ids must be unique".into());
        }
        if !["bar", "line", "table"].contains(&required_string(object, "type", 10)?.as_str()) {
            return Err("unknown chart type".into());
        }
        required_string(object, "title", 160)?;
        Uuid::parse_str(&required_string(object, "source_id", 36)?)
            .map_err(|_| "source_id must be a UUID")?;
        required_id(object, "tab_id")?;
        let range = required_string(object, "range", 15)?;
        let (start, end) = range.split_once(':').ok_or("range must look like A1:B10")?;
        let (start_row, start_column) = coordinate(start)?;
        let (end_row, end_column) = coordinate(end)?;
        if start_row > end_row
            || start_column > end_column
            || (end_row - start_row + 1) * (end_column - start_column + 1) > 10_000
        {
            return Err("chart range is inverted or too large".into());
        }
    }
    Ok(())
}

pub fn validate_document(kind: &str, document: &Value) -> Result<(), String> {
    if serde_json::to_vec(document)
        .map_err(|error| error.to_string())?
        .len()
        > MAX_DOCUMENT_BYTES
    {
        return Err("document exceeds the 512 KiB limit".into());
    }
    match kind {
        "whiteboard" => validate_whiteboard(document),
        "sheet" => validate_sheet(document),
        "dashboard" => validate_dashboard(document),
        _ => Err("kind must be whiteboard, sheet or dashboard".into()),
    }
}

fn select_artifact(with_document: bool) -> String {
    let document = if with_document {
        "d.document"
    } else {
        "NULL::jsonb"
    };
    format!(
        "SELECT a.id, a.owner_id, a.kind, a.title, d.revision, {document} AS document,
                a.created_at, d.updated_at,
                CASE WHEN a.owner_id = nullif(current_setting('harness.user_id', true), '')::uuid THEN 'owner' ELSE m.role END AS access,
                (a.owner_id = nullif(current_setting('harness.user_id', true), '')::uuid OR m.role = 'edit') AS can_edit,
                CASE WHEN a.owner_id = nullif(current_setting('harness.user_id', true), '')::uuid THEN a.conversation_id END AS conversation_id,
                CASE WHEN a.owner_id = nullif(current_setting('harness.user_id', true), '')::uuid THEN a.project_id END AS project_id
         FROM artifacts a
         JOIN artifact_documents d ON d.artifact_id = a.id
         LEFT JOIN artifact_members m ON m.artifact_id = a.id
             AND m.user_id = nullif(current_setting('harness.user_id', true), '')::uuid"
    )
}

pub async fn list_artifacts(tx: &mut Tx) -> ApiResult<Vec<Artifact>> {
    list_scoped(tx, ArtifactScope::default()).await
}

/// All visible artifacts, or those of one chat, or of one project (made in the
/// project directly or in any of its chats).
pub async fn list_scoped(tx: &mut Tx, scope: ArtifactScope) -> ApiResult<Vec<Artifact>> {
    let (filter, id) = match (scope.conversation_id, scope.project_id) {
        (Some(c), _) => ("WHERE a.conversation_id = $1", Some(c)),
        (None, Some(p)) => (
            "WHERE a.project_id = $1 OR a.conversation_id IN (SELECT id FROM conversations WHERE project_id = $1)",
            Some(p),
        ),
        (None, None) => ("", None),
    };
    let sql = format!(
        "{} {filter} ORDER BY d.updated_at DESC LIMIT 200",
        select_artifact(false)
    );
    let q = sqlx::query_as(&sql);
    let q = match id { Some(id) => q.bind(id), None => q };
    Ok(q.fetch_all(&mut **tx).await?)
}

/// Check the caller owns the chat/project and fill the project from the chat.
pub async fn resolve_scope(tx: &mut Tx, user: &User, scope: ArtifactScope) -> ApiResult<ArtifactScope> {
    let mut out = scope;
    if let Some(conversation) = scope.conversation_id {
        let project: Option<Option<Uuid>> = sqlx::query_scalar(
            "SELECT project_id FROM conversations WHERE id = $1 AND owner_id = $2",
        )
        .bind(conversation)
        .bind(user.id)
        .fetch_optional(&mut **tx)
        .await?;
        let Some(project) = project else {
            return Err(ApiError::BadRequest("chat not found, or not yours".into()));
        };
        if out.project_id.is_none() {
            out.project_id = project;
        }
    }
    if let Some(project) = out.project_id {
        let mine: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM projects WHERE id = $1 AND owner_id = $2)")
            .bind(project)
            .bind(user.id)
            .fetch_one(&mut **tx)
            .await?;
        if !mine {
            return Err(ApiError::BadRequest("project not found, or not yours".into()));
        }
    }
    Ok(out)
}

pub async fn get_artifact(tx: &mut Tx, id: Uuid) -> ApiResult<Artifact> {
    let sql = format!("{} WHERE a.id = $1", select_artifact(true));
    Ok(sqlx::query_as(&sql)
        .bind(id)
        .fetch_optional(&mut **tx)
        .await?
        .ok_or(ApiError::NotFound)?)
}

/// Computed content is caller-scoped and never persisted or cached. Source
/// authorization is evaluated anew even when the dashboard revision is unchanged.
pub async fn computed_view(tx: &mut Tx, id: Uuid, query: &ComputedQuery) -> ApiResult<Value> {
    let artifact = get_artifact(tx, id).await?;
    let document = artifact.document.as_ref().ok_or(ApiError::NotFound)?;
    let data = match artifact.kind.as_str() {
        "sheet" => {
            crate::artifact_calc::sheet(document, query.tab_id.as_deref(), query.range.as_deref())
                .map_err(ApiError::BadRequest)?
        }
        "dashboard" => {
            let mut charts = Vec::new();
            let mut cells = 0;
            for chart in document["charts"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|c| query.chart_id.as_ref().is_none_or(|id| c["id"] == *id))
            {
                let source_id = chart["source_id"]
                    .as_str()
                    .and_then(|s| Uuid::parse_str(s).ok())
                    .ok_or(ApiError::NotFound)?;
                let source = match get_artifact(tx, source_id).await {
                    Ok(source) if source.kind == "sheet" => source,
                    Ok(_) | Err(ApiError::NotFound) => {
                        charts.push(json!({"id":chart["id"],"error":"source_unavailable"}));
                        continue;
                    }
                    Err(e) => return Err(e),
                };
                let view = crate::artifact_calc::sheet(
                    source.document.as_ref().unwrap(),
                    chart["tab_id"].as_str(),
                    chart["range"].as_str(),
                );
                match view {
                    Ok(view) => {
                        cells += view["values"].as_object().map_or(0, |v| v.len());
                        if cells > 20000 {
                            return Err(ApiError::BadRequest(
                                "computed view exceeds 20000 cells; select chart_id".into(),
                            ));
                        }
                        charts.push(json!({"id":chart["id"],"source_id":source.id,"source_revision":source.revision,"tab_id":view["tab_id"],"range":view["range"],"matrix":view["matrix"],"series":crate::artifact_calc::series(&view["matrix"])}));
                    }
                    Err(_) => charts.push(json!({"id":chart["id"],"error":"range_unavailable"})),
                }
            }
            if query.chart_id.is_some() && charts.is_empty() {
                return Err(ApiError::BadRequest("selected chart is unavailable".into()));
            }
            json!({"charts":charts})
        }
        _ => {
            return Err(ApiError::BadRequest(
                "computed views require a sheet or dashboard".into(),
            ));
        }
    };
    let result =
        json!({"artifact_id":id,"revision":artifact.revision,"kind":artifact.kind,"computed":data});
    if serde_json::to_vec(&result).map_or(true, |v| v.len() > 2 * 1024 * 1024) {
        return Err(ApiError::BadRequest(
            "computed view exceeds 2 MiB; select a smaller range or chart".into(),
        ));
    }
    Ok(result)
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ComputedQuery {
    pub tab_id: Option<String>,
    pub range: Option<String>,
    pub chart_id: Option<String>,
}

pub async fn computed(
    State(st): State<AppState>,
    u: AuthUser,
    Path(id): Path<Uuid>,
    axum::extract::Query(query): axum::extract::Query<ComputedQuery>,
) -> ApiResult<impl axum::response::IntoResponse> {
    let mut tx = db::tenant_tx(&st.db, u.user.id).await?;
    let data = computed_view(&mut tx, id, &query).await?;
    tx.commit().await?;
    Ok((
        [(axum::http::header::CACHE_CONTROL, "no-store")],
        Json(data),
    ))
}

pub(crate) async fn validate_dashboard_sources(tx: &mut Tx, document: &Value) -> ApiResult<()> {
    let Some(charts) = document.get("charts").and_then(Value::as_array) else {
        return Ok(());
    };
    for chart in charts {
        let id = chart
            .get("source_id")
            .and_then(Value::as_str)
            .and_then(|id| Uuid::parse_str(id).ok())
            .ok_or_else(|| ApiError::BadRequest("dashboard source is invalid".into()))?;
        let kind = sqlx::query_scalar::<_, String>("SELECT kind FROM artifacts WHERE id = $1")
            .bind(id)
            .fetch_optional(&mut **tx)
            .await?
            .ok_or_else(|| {
                ApiError::BadRequest("dashboard source is unavailable or not a sheet".into())
            })?;
        if kind != "sheet" {
            return Err(ApiError::BadRequest(
                "dashboard source is unavailable or not a sheet".into(),
            ));
        }
    }
    Ok(())
}

pub async fn create_artifact(
    tx: &mut Tx,
    user: &User,
    kind: &str,
    title: &str,
    document: Value,
) -> ApiResult<Artifact> {
    create_artifact_in(tx, user, kind, title, document, ArtifactScope::default()).await
}

pub async fn create_artifact_in(
    tx: &mut Tx,
    user: &User,
    kind: &str,
    title: &str,
    document: Value,
    scope: ArtifactScope,
) -> ApiResult<Artifact> {
    let scope = resolve_scope(tx, user, scope).await?;
    validate_document(kind, &document).map_err(ApiError::BadRequest)?;
    validate_dashboard_sources(tx, &document).await?;
    let title = valid_title(title)?;
    let id = new_id();
    sqlx::query("INSERT INTO artifacts (id, owner_id, kind, title, conversation_id, project_id) VALUES ($1, $2, $3, $4, $5, $6)")
        .bind(id)
        .bind(user.id)
        .bind(kind)
        .bind(&title)
        .bind(scope.conversation_id)
        .bind(scope.project_id)
        .execute(&mut **tx)
        .await?;
    sqlx::query("INSERT INTO artifact_documents (artifact_id, owner_id, revision, document) VALUES ($1, $2, 1, $3)")
        .bind(id).bind(user.id).bind(&document).execute(&mut **tx).await?;
    sqlx::query("INSERT INTO artifact_revisions (artifact_id, revision, owner_id, actor_id, actor_email, document) VALUES ($1, 1, $2, $2, $3, $4)")
        .bind(id).bind(user.id).bind(&user.email).bind(&document).execute(&mut **tx).await?;
    get_artifact(tx, id).await
}

fn valid_title(title: &str) -> ApiResult<String> {
    let title = title.trim();
    if title.is_empty() || title.chars().count() > 160 {
        return Err(ApiError::BadRequest(
            "title must contain between 1 and 160 characters".into(),
        ));
    }
    Ok(title.to_string())
}

/// Serialize proposal approval with access/title/deletion changes. Row locks on
/// member rows also apply owner-only UPDATE RLS, excluding legitimate editors.
pub(crate) async fn lock_access(tx: &mut Tx, id: Uuid) -> ApiResult<()> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1,0))")
        .bind(format!("artifact-access:{id}")).execute(&mut **tx).await?;
    Ok(())
}

pub async fn rename_artifact(
    tx: &mut Tx,
    user: &User,
    id: Uuid,
    title: &str,
) -> ApiResult<Artifact> {
    lock_access(tx, id).await?;
    let artifact = get_artifact(tx, id).await?;
    if artifact.owner_id != user.id {
        return Err(ApiError::Forbidden(
            "only the owner can rename this artifact".into(),
        ));
    }
    let title = valid_title(title)?;
    sqlx::query("UPDATE artifacts SET title = $2 WHERE id = $1")
        .bind(id)
        .bind(title)
        .execute(&mut **tx)
        .await?;
    get_artifact(tx, id).await
}

/// The shared document write path for web, future model tools and meeting updates.
pub async fn update_document(
    tx: &mut Tx,
    user: &User,
    id: Uuid,
    document: Value,
    expected_revision: i64,
) -> ApiResult<Artifact> {
    let artifact = get_artifact(tx, id).await?;
    if !artifact.can_edit {
        return Err(ApiError::Forbidden(
            "this artifact is read-only for you".into(),
        ));
    }
    validate_document(&artifact.kind, &document).map_err(ApiError::BadRequest)?;
    validate_dashboard_sources(tx, &document).await?;
    if artifact.revision != expected_revision {
        return Err(ApiError::Conflict(
            "artifact changed elsewhere; reload or keep your local draft".into(),
        ));
    }
    let result = sqlx::query(
        "UPDATE artifact_documents SET document = $2, revision = revision + 1, updated_at = now()
         WHERE artifact_id = $1 AND revision = $3",
    )
    .bind(id)
    .bind(&document)
    .bind(expected_revision)
    .execute(&mut **tx)
    .await?;
    if result.rows_affected() != 1 {
        return Err(ApiError::Conflict(
            "artifact changed elsewhere; reload or keep your local draft".into(),
        ));
    }
    sqlx::query(
        "INSERT INTO artifact_revisions (artifact_id, revision, owner_id, actor_id, actor_email, document)
         VALUES ($1, $2, $3, $4, $5, $6)",
    ).bind(id).bind(expected_revision + 1).bind(artifact.owner_id).bind(user.id).bind(&user.email).bind(&document)
        .execute(&mut **tx).await?;
    get_artifact(tx, id).await
}

pub async fn delete_artifact(tx: &mut Tx, user: &User, id: Uuid) -> ApiResult<()> {
    lock_access(tx, id).await?;
    let artifact = get_artifact(tx, id).await?;
    if artifact.owner_id != user.id {
        return Err(ApiError::Forbidden(
            "only the owner can delete this artifact".into(),
        ));
    }
    sqlx::query("DELETE FROM artifacts WHERE id = $1 AND owner_id = $2")
        .bind(id)
        .bind(user.id)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

pub async fn history(tx: &mut Tx, id: Uuid) -> ApiResult<Vec<Revision>> {
    get_artifact(tx, id).await?;
    Ok(sqlx::query_as(
        "SELECT revision, actor_id, actor_email, document, created_at FROM artifact_revisions
         WHERE artifact_id = $1 ORDER BY revision DESC LIMIT 50",
    )
    .bind(id)
    .fetch_all(&mut **tx)
    .await?)
}

pub async fn restore_artifact(
    tx: &mut Tx,
    user: &User,
    id: Uuid,
    revision: i64,
    expected_revision: i64,
) -> ApiResult<Artifact> {
    let artifact = get_artifact(tx, id).await?;
    if !artifact.can_edit {
        return Err(ApiError::Forbidden(
            "this artifact is read-only for you".into(),
        ));
    }
    let document = sqlx::query_scalar::<_, Value>(
        "SELECT document FROM artifact_revisions WHERE artifact_id = $1 AND revision = $2",
    )
    .bind(id)
    .bind(revision)
    .fetch_optional(&mut **tx)
    .await?
    .ok_or(ApiError::NotFound)?;
    update_document(tx, user, id, document, expected_revision).await
}

async fn owned_artifact(tx: &mut Tx, user: &User, id: Uuid) -> ApiResult<Artifact> {
    let artifact = get_artifact(tx, id).await?;
    if artifact.owner_id != user.id {
        return Err(ApiError::Forbidden(
            "only the owner can manage members".into(),
        ));
    }
    Ok(artifact)
}

pub async fn list_members(tx: &mut Tx, user: &User, id: Uuid) -> ApiResult<Vec<Member>> {
    owned_artifact(tx, user, id).await?;
    Ok(sqlx::query_as(
        "SELECT m.user_id, u.email, u.name, m.role, m.created_at FROM artifact_members m
         JOIN users u ON u.id = m.user_id WHERE m.artifact_id = $1 ORDER BY u.email",
    )
    .bind(id)
    .fetch_all(&mut **tx)
    .await?)
}

pub async fn grant_member(
    tx: &mut Tx,
    user: &User,
    id: Uuid,
    email: &str,
    role: &str,
) -> ApiResult<Member> {
    lock_access(tx, id).await?;
    let artifact = owned_artifact(tx, user, id).await?;
    if !["view", "edit"].contains(&role) {
        return Err(ApiError::BadRequest("role must be view or edit".into()));
    }
    let email = accounts::normalize_email(email).map_err(ApiError::BadRequest)?;
    let target = sqlx::query_as::<_, (Uuid, String, String)>(
        "SELECT id, email, name FROM users WHERE email = $1 AND NOT disabled AND role IN ('admin', 'user')",
    ).bind(&email).fetch_optional(&mut **tx).await?
        .filter(|(target_id, _, _)| *target_id != artifact.owner_id)
        .ok_or_else(|| ApiError::BadRequest("member could not be added; check the email and account status".into()))?;
    sqlx::query(
        "INSERT INTO artifact_members (artifact_id, user_id, owner_id, role) VALUES ($1, $2, $3, $4)
         ON CONFLICT (artifact_id, user_id) DO UPDATE SET role = EXCLUDED.role",
    ).bind(id).bind(target.0).bind(artifact.owner_id).bind(role).execute(&mut **tx).await?;
    Ok(Member {
        user_id: target.0,
        email: target.1,
        name: target.2,
        role: role.into(),
        created_at: Utc::now(),
    })
}

pub async fn remove_member(tx: &mut Tx, user: &User, id: Uuid, member_id: Uuid) -> ApiResult<()> {
    lock_access(tx, id).await?;
    owned_artifact(tx, user, id).await?;
    sqlx::query("DELETE FROM artifact_members WHERE artifact_id = $1 AND user_id = $2")
        .bind(id)
        .bind(member_id)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

#[derive(Deserialize)]
pub struct CreateArtifact {
    kind: String,
    title: String,
    document: Option<Value>,
    #[serde(default)]
    conversation_id: Option<Uuid>,
    #[serde(default)]
    project_id: Option<Uuid>,
}

pub async fn create(
    State(st): State<AppState>,
    u: AuthUser,
    Json(body): Json<CreateArtifact>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    if !["whiteboard", "sheet", "dashboard"].contains(&body.kind.as_str()) {
        return Err(ApiError::BadRequest(
            "kind must be whiteboard, sheet or dashboard".into(),
        ));
    }
    let document = body
        .document
        .unwrap_or_else(|| default_document(&body.kind));
    let mut tx = db::tenant_tx(&st.db, u.user.id).await?;
    let scope = ArtifactScope { conversation_id: body.conversation_id, project_id: body.project_id };
    let artifact = create_artifact_in(&mut tx, &u.user, &body.kind, &body.title, document, scope).await?;
    tx.commit().await?;
    Ok((StatusCode::CREATED, Json(json!({ "artifact": artifact }))))
}

pub async fn list(
    State(st): State<AppState>,
    u: AuthUser,
    axum::extract::Query(scope): axum::extract::Query<ArtifactScope>,
) -> ApiResult<Json<Value>> {
    let mut tx = db::tenant_tx(&st.db, u.user.id).await?;
    let artifacts = list_scoped(&mut tx, scope).await?;
    tx.commit().await?;
    Ok(Json(json!({ "data": artifacts })))
}

pub async fn get(
    State(st): State<AppState>,
    u: AuthUser,
    Path(id): Path<Uuid>,
) -> ApiResult<Json<Value>> {
    let mut tx = db::tenant_tx(&st.db, u.user.id).await?;
    let artifact = get_artifact(&mut tx, id).await?;
    tx.commit().await?;
    Ok(Json(json!({ "artifact": artifact })))
}

#[derive(Deserialize)]
pub struct PatchArtifact {
    title: Option<String>,
    document: Option<Value>,
    revision: Option<i64>,
}

pub async fn patch(
    State(st): State<AppState>,
    u: AuthUser,
    Path(id): Path<Uuid>,
    Json(body): Json<PatchArtifact>,
) -> ApiResult<Json<Value>> {
    if body.title.is_none() && body.document.is_none() {
        return Err(ApiError::BadRequest("title or document is required".into()));
    }
    let mut tx = db::tenant_tx(&st.db, u.user.id).await?;
    if let Some(title) = body.title {
        rename_artifact(&mut tx, &u.user, id, &title).await?;
    }
    let artifact = if let Some(document) = body.document {
        let revision = body.revision.ok_or_else(|| {
            ApiError::BadRequest("revision is required when saving a document".into())
        })?;
        update_document(&mut tx, &u.user, id, document, revision).await?
    } else {
        get_artifact(&mut tx, id).await?
    };
    tx.commit().await?;
    Ok(Json(json!({ "artifact": artifact })))
}

pub async fn remove(
    State(st): State<AppState>,
    u: AuthUser,
    Path(id): Path<Uuid>,
) -> ApiResult<StatusCode> {
    let mut tx = db::tenant_tx(&st.db, u.user.id).await?;
    delete_artifact(&mut tx, &u.user, id).await?;
    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}

pub async fn revisions(
    State(st): State<AppState>,
    u: AuthUser,
    Path(id): Path<Uuid>,
) -> ApiResult<Json<Value>> {
    let mut tx = db::tenant_tx(&st.db, u.user.id).await?;
    let revisions = history(&mut tx, id).await?;
    tx.commit().await?;
    Ok(Json(json!({ "data": revisions })))
}

#[derive(Deserialize)]
pub struct RestoreArtifact {
    revision: i64,
}

pub async fn restore(
    State(st): State<AppState>,
    u: AuthUser,
    Path((id, revision)): Path<(Uuid, i64)>,
    Json(body): Json<RestoreArtifact>,
) -> ApiResult<Json<Value>> {
    let mut tx = db::tenant_tx(&st.db, u.user.id).await?;
    let artifact = restore_artifact(&mut tx, &u.user, id, revision, body.revision).await?;
    tx.commit().await?;
    Ok(Json(json!({ "artifact": artifact })))
}

#[derive(Deserialize)]
pub struct GrantMember {
    email: String,
    role: String,
}

pub async fn members(
    State(st): State<AppState>,
    u: AuthUser,
    Path(id): Path<Uuid>,
) -> ApiResult<Json<Value>> {
    let mut tx = db::tenant_tx(&st.db, u.user.id).await?;
    let members = list_members(&mut tx, &u.user, id).await?;
    tx.commit().await?;
    Ok(Json(json!({ "data": members })))
}

pub async fn grant(
    State(st): State<AppState>,
    u: AuthUser,
    Path(id): Path<Uuid>,
    Json(body): Json<GrantMember>,
) -> ApiResult<Json<Value>> {
    let mut tx = db::tenant_tx(&st.db, u.user.id).await?;
    let member = grant_member(&mut tx, &u.user, id, &body.email, &body.role).await?;
    tx.commit().await?;
    Ok(Json(json!({ "member": member })))
}

pub async fn revoke(
    State(st): State<AppState>,
    u: AuthUser,
    Path((id, member_id)): Path<(Uuid, Uuid)>,
) -> ApiResult<StatusCode> {
    let mut tx = db::tenant_tx(&st.db, u.user.id).await?;
    remove_member(&mut tx, &u.user, id, member_id).await?;
    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Serialize, FromRow)]
pub struct RevisionStatus {
    revision: i64,
    updated_at: DateTime<Utc>,
}

pub async fn revision(
    State(st): State<AppState>,
    u: AuthUser,
    Path(id): Path<Uuid>,
) -> ApiResult<Json<RevisionStatus>> {
    let mut tx = db::tenant_tx(&st.db, u.user.id).await?;
    let status = sqlx::query_as::<_, RevisionStatus>(
        "SELECT revision, updated_at FROM artifact_documents WHERE artifact_id = $1",
    )
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or(ApiError::NotFound)?;
    tx.commit().await?;
    Ok(Json(status))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_whiteboard_references_and_numbers() {
        let mut document = default_document("whiteboard");
        document["elements"] = json!([{ "id": "one", "type": "note", "x": 0, "y": 0, "width": 160, "height": 100, "text": "Hello", "color": "#fff59d" }]);
        document["connectors"] = json!([{ "id": "line", "from": "one", "to": "missing", "label": "", "color": "#64748b" }]);
        assert!(
            validate_document("whiteboard", &document)
                .unwrap_err()
                .contains("missing element")
        );
        document["connectors"][0]["to"] = json!("one");
        assert!(validate_document("whiteboard", &document).is_ok());
        document["connectors"][0]["from"] = json!("line");
        assert!(validate_document("whiteboard", &document).is_err());
        document["connectors"][0]["from"] = json!("one");
        document["connectors"].as_array_mut().unwrap().push(json!({
            "id": "second", "from": "one", "to": "line", "label": "", "color": "#64748b"
        }));
        assert!(validate_document("whiteboard", &document).is_err());
        document["connectors"][1]["to"] = json!("one");
        assert!(validate_document("whiteboard", &document).is_ok());
        document["connectors"][1]["id"] = json!("one");
        assert!(validate_document("whiteboard", &document).is_err());
        document["connectors"] = json!([]);
        assert!(validate_document("whiteboard", &document).is_ok());
        document["elements"][0]["x"] = json!(f64::INFINITY);
        assert!(validate_document("whiteboard", &document).is_err());
        document["elements"][0]["x"] = json!(0);
        document["elements"][0]["script"] = json!("alert(1)");
        assert!(
            validate_document("whiteboard", &document)
                .unwrap_err()
                .contains("unknown field")
        );
    }

    #[test]
    fn validates_sheet_formulas_and_coordinates() {
        assert_eq!(coordinate("A1").unwrap(), (1, 1));
        assert_eq!(coordinate("A10").unwrap(), (10, 1));
        for invalid in ["A0", "A00", "A01", "A201", "BA1"] {
            assert!(coordinate(invalid).is_err(), "accepted {invalid}");
        }

        let mut document = default_document("sheet");
        document["tabs"][0]["cells"] = json!({
            "A1": { "value": "2" },
            "A2": { "value": "=A1*3+SUM(A1:A2)" },
            "B2": { "value": "=AVERAGE(A1:A2)" }
        });
        assert!(validate_document("sheet", &document).is_ok());
        for formula in [
            "=1 + 2",
            "=1e3 + 2E-2",
            "=+1 - -2",
            "=1e+2 + 2e-1",
            "=1/0",
            "=AZ200",
            "=SUM(AZ199:AZ200)",
        ] {
            document["tabs"][0]["cells"]["A1"] = json!({ "value": formula });
            assert!(
                validate_document("sheet", &document).is_ok(),
                "rejected {formula}"
            );
        }
        for formula in [
            "=A0",
            "=A01",
            "=A201",
            "=BA1",
            "=NOPE(A1)",
            "=1+",
            "=1e+",
            "=1e + 2",
            "=1 e2",
            "=1..2",
            "=1/0/(*2)",
            "=SUM()",
            "=SUM(B2:A1)",
        ] {
            document["tabs"][0]["cells"]["A1"] = json!({ "value": formula });
            assert!(
                validate_document("sheet", &document).is_err(),
                "accepted {formula}"
            );
        }
        document["tabs"][0]["cells"] = json!({
            "A1": { "value": "1" },
            "A10": { "value": "=A1*2" }
        });
        assert!(validate_document("sheet", &document).is_ok());
        document["tabs"][0]["cells"]["A01"] = json!({ "value": "text" });
        assert!(validate_document("sheet", &document).is_err());
        document["tabs"][0]["cells"]["not-a-cell"] = json!({ "value": "text" });
        assert!(validate_document("sheet", &document).is_err());
    }

    #[test]
    fn validates_dashboard_shape_and_payload_limit() {
        let mut document = default_document("dashboard");
        document["charts"] = json!([{ "id": "chart", "type": "bar", "title": "Sales", "source_id": new_id(), "tab_id": "tab-1", "range": "A1:B8" }]);
        assert!(validate_document("dashboard", &document).is_ok());
        document["charts"][0]["range"] = json!("B8:A1");
        assert!(validate_document("dashboard", &document).is_err());
        let mut sheet = default_document("sheet");
        sheet["tabs"][0]["cells"]["A1"] = json!({ "value": "x".repeat(MAX_DOCUMENT_BYTES + 1) });
        assert!(
            validate_document("sheet", &sheet)
                .unwrap_err()
                .contains("512 KiB")
        );
    }
}
