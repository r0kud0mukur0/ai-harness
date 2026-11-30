//! Bounded spreadsheet evaluation. No code execution, IO or cross-tab references.
//! The browser evaluator shares this crate's tests/fixtures/artifact-computed.json.
use crate::artifacts::coordinate;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashSet};

type CalcResult<T> = Result<T, String>;

pub fn cell_name(row: i64, mut column: i64) -> String {
    let mut name = String::new();
    while column > 0 {
        name.insert(0, char::from(b'A' + ((column - 1) % 26) as u8));
        column = (column - 1) / 26;
    }
    format!("{name}{row}")
}

pub fn range_bounds(range: &str) -> CalcResult<((i64, i64), (i64, i64))> {
    let (a, b) = range.split_once(':').ok_or("#REF!")?;
    let (a, b) = (
        coordinate(a).map_err(|_| "#REF!")?,
        coordinate(b).map_err(|_| "#REF!")?,
    );
    if a.0 > b.0 || a.1 > b.1 || (b.0 - a.0 + 1) * (b.1 - a.1 + 1) > 10000 {
        return Err("#REF!".into());
    }
    Ok((a, b))
}

struct Calculator<'a> {
    tab: &'a Value,
    cache: BTreeMap<String, Value>,
    visiting: HashSet<String>,
    operations: usize,
    depth: usize,
}

impl<'a> Calculator<'a> {
    fn new(tab: &'a Value) -> Self {
        Self {
            tab,
            cache: BTreeMap::new(),
            visiting: HashSet::new(),
            operations: 0,
            depth: 0,
        }
    }
    fn numeric(&mut self, name: &str) -> CalcResult<f64> {
        self.operations += 1;
        if self.operations > 50000 {
            return Err("#LIMIT!".into());
        }
        let value = self.display(name);
        if let Some(n) = value.as_f64() {
            return Ok(n);
        }
        match value.as_str() {
            Some("") => Ok(0.0),
            Some(s) if s.starts_with('#') => Err(s.to_owned()),
            _ => Err("#VALUE!".into()),
        }
    }
    fn display(&mut self, name: &str) -> Value {
        if let Some(value) = self.cache.get(name) {
            return value.clone();
        }
        if self.visiting.contains(name) {
            return json!("#CYCLE!");
        }
        if self.visiting.len() >= 200 {
            return json!("#LIMIT!");
        }
        self.visiting.insert(name.into());
        let raw = self.tab["cells"][name]["value"]
            .as_str()
            .unwrap_or("")
            .to_owned();
        let value = if let Some(formula) = raw.strip_prefix('=') {
            if raw.len() > 512 {
                json!("#LIMIT!")
            } else {
                match (Parser {
                    source: formula.as_bytes(),
                    position: 0,
                    calc: self,
                })
                .parse()
                {
                    Ok(n) => json!(round(n)),
                    Err(e) => json!(e),
                }
            }
        } else if numeric_literal(js_trim(&raw)) {
            match js_trim(&raw).parse::<f64>() {
                Ok(n) if n.is_finite() => json!(n),
                _ => json!("#NUM!"),
            }
        } else {
            json!(raw)
        };
        self.visiting.remove(name);
        self.cache.insert(name.into(), value.clone());
        value
    }
}

fn round(n: f64) -> f64 {
    let rounded = format!("{n:.11e}");
    let value: f64 = rounded.parse().unwrap_or(n);
    if n == 0.0 || value.abs() >= n.abs() {
        return value;
    }
    // Rust formatting uses ties-to-even; JS toPrecision(12) chooses the larger
    // magnitude at an exact decimal midpoint. Detect ties using the exact binary
    // significand, avoiding an inexact n/10^k comparison near a rounding boundary.
    let scientific = format!("{:e}", n.abs());
    let k = scientific
        .split_once('e')
        .unwrap()
        .1
        .parse::<i32>()
        .unwrap()
        - 11;
    let bits = n.abs().to_bits();
    let exponent = ((bits >> 52) & 0x7ff) as i32;
    let significand = (bits & ((1_u64 << 52) - 1)) | if exponent == 0 { 0 } else { 1_u64 << 52 };
    let zeros = significand.trailing_zeros();
    let odd = significand >> zeros;
    let binary_power = (if exponent == 0 {
        -1074
    } else {
        exponent - 1023 - 52
    }) + zeros as i32;
    let tie = binary_power == k - 1 && (k < 0 || (k <= 22 && odd % 5_u64.pow(k as u32) == 0));
    if !tie {
        return value;
    }
    let mantissa = rounded
        .split_once('e')
        .unwrap()
        .0
        .trim_start_matches('-')
        .replace('.', "");
    let incremented = mantissa.parse::<u64>().unwrap() + 1;
    format!(
        "{}{incremented}e{k}",
        if n.is_sign_negative() { "-" } else { "" }
    )
    .parse()
    .unwrap_or(value)
}

fn js_trim(s: &str) -> &str {
    s.trim_matches(crate::artifacts::formula_space)
}
fn finite(n: f64) -> CalcResult<f64> {
    if n.is_finite() {
        Ok(n)
    } else {
        Err("#NUM!".into())
    }
}

// Same decimal grammar as the browser: no leading +, hex, Infinity or NaN.
fn numeric_literal(s: &str) -> bool {
    let s = s.strip_prefix('-').unwrap_or(s);
    if s.is_empty() {
        return false;
    }
    let mut parts = s.split(['e', 'E']);
    let mantissa = parts.next().unwrap();
    let exponent = parts.next();
    if parts.next().is_some() {
        return false;
    }
    if let Some(e) = exponent {
        let e = e.strip_prefix(['+', '-']).unwrap_or(e);
        if e.is_empty() || !e.bytes().all(|b| b.is_ascii_digit()) {
            return false;
        }
    }
    let mut digits = 0;
    let mut dots = 0;
    for b in mantissa.bytes() {
        if b.is_ascii_digit() {
            digits += 1;
        } else if b == b'.' {
            dots += 1;
        } else {
            return false;
        }
    }
    digits > 0 && dots <= 1
}

struct Parser<'a, 'b, 'c> {
    source: &'a [u8],
    position: usize,
    calc: &'b mut Calculator<'c>,
}
impl Parser<'_, '_, '_> {
    fn space(&mut self) {
        crate::artifacts::formula_whitespace(self.source, &mut self.position);
    }
    fn eat(&mut self, c: u8) -> bool {
        self.space();
        if self.source.get(self.position) == Some(&c) {
            self.position += 1;
            true
        } else {
            false
        }
    }
    fn parse(mut self) -> CalcResult<f64> {
        let value = self.expression()?;
        self.space();
        if self.position != self.source.len() {
            return Err("#ERROR!".into());
        }
        finite(value)
    }
    fn expression(&mut self) -> CalcResult<f64> {
        let mut v = self.term()?;
        loop {
            if self.eat(b'+') {
                v = finite(v + self.term()?)?;
            } else if self.eat(b'-') {
                v = finite(v - self.term()?)?;
            } else {
                return Ok(v);
            }
        }
    }
    fn term(&mut self) -> CalcResult<f64> {
        let mut v = self.factor()?;
        loop {
            if self.eat(b'*') {
                v = finite(v * self.factor()?)?;
            } else if self.eat(b'/') {
                let d = self.factor()?;
                if d == 0.0 {
                    return Err("#DIV/0!".into());
                }
                v = finite(v / d)?;
            } else {
                return Ok(v);
            }
        }
    }
    fn factor(&mut self) -> CalcResult<f64> {
        if self.calc.depth >= 200 {
            return Err("#LIMIT!".into());
        }
        self.calc.depth += 1;
        let result = if self.eat(b'+') {
            self.factor()
        } else if self.eat(b'-') {
            self.factor().map(|v| -v)
        } else {
            self.primary()
        };
        self.calc.depth -= 1;
        result
    }
    fn reference(&mut self) -> CalcResult<String> {
        self.space();
        let start = self.position;
        while self
            .source
            .get(self.position)
            .is_some_and(u8::is_ascii_uppercase)
        {
            self.position += 1;
        }
        let letters = std::str::from_utf8(&self.source[start..self.position])
            .unwrap_or("")
            .to_owned();
        self.space();
        let start = self.position;
        while self
            .source
            .get(self.position)
            .is_some_and(u8::is_ascii_digit)
        {
            self.position += 1;
        }
        let name = format!(
            "{letters}{}",
            std::str::from_utf8(&self.source[start..self.position]).unwrap_or("")
        );
        coordinate(&name).map_err(|_| "#REF!")?;
        Ok(name)
    }
    fn check_reference(&self, name: &str) -> CalcResult<()> {
        let (r, c) = coordinate(name).map_err(|_| "#REF!")?;
        if r > self.calc.tab["rows"].as_i64().unwrap_or(0)
            || c > self.calc.tab["columns"].as_i64().unwrap_or(0)
        {
            return Err("#REF!".into());
        }
        Ok(())
    }
    fn primary(&mut self) -> CalcResult<f64> {
        self.space();
        if self.eat(b'(') {
            let v = self.expression()?;
            if !self.eat(b')') {
                return Err("#ERROR!".into());
            }
            return Ok(v);
        }
        let start = self.position;
        if self
            .source
            .get(start)
            .is_some_and(|b| b.is_ascii_digit() || *b == b'.')
        {
            while self
                .source
                .get(self.position)
                .is_some_and(|b| b.is_ascii_digit() || *b == b'.')
            {
                self.position += 1;
            }
            if matches!(self.source.get(self.position), Some(b'e' | b'E')) {
                self.position += 1;
                if matches!(self.source.get(self.position), Some(b'+' | b'-')) {
                    self.position += 1;
                }
                while self
                    .source
                    .get(self.position)
                    .is_some_and(u8::is_ascii_digit)
                {
                    self.position += 1;
                }
            }
            return finite(
                std::str::from_utf8(&self.source[start..self.position])
                    .unwrap_or("")
                    .parse()
                    .map_err(|_| "#ERROR!")?,
            );
        }
        while self
            .source
            .get(self.position)
            .is_some_and(u8::is_ascii_uppercase)
        {
            self.position += 1;
        }
        if start == self.position {
            return Err("#ERROR!".into());
        }
        let name = std::str::from_utf8(&self.source[start..self.position])
            .unwrap_or("")
            .to_owned();
        if self.eat(b'(') {
            return self.function(&name);
        }
        self.position = start;
        let name = self.reference()?;
        self.check_reference(&name)?;
        self.calc.numeric(&name)
    }
    fn function(&mut self, name: &str) -> CalcResult<f64> {
        if !["SUM", "AVERAGE", "MIN", "MAX"].contains(&name) {
            return Err("#ERROR!".into());
        }
        let mut values = Vec::new();
        for arg in 0..=32 {
            if arg == 32 {
                return Err("#LIMIT!".into());
            }
            let saved = self.position;
            let range = self.reference().ok().and_then(|a| {
                if self.eat(b':') {
                    Some((a, self.reference()))
                } else {
                    None
                }
            });
            if let Some((a, b)) = range {
                let b = b?;
                self.check_reference(&b)?;
                let (a, b) = range_bounds(&format!("{a}:{b}"))?;
                for r in a.0..=b.0 {
                    for c in a.1..=b.1 {
                        values.push(self.calc.numeric(&cell_name(r, c))?);
                    }
                }
            } else {
                self.position = saved;
                values.push(self.expression()?);
            }
            if self.eat(b')') {
                break;
            }
            if !self.eat(b',') {
                return Err("#ERROR!".into());
            }
        }
        finite(match name {
            "SUM" => values.iter().sum(),
            "AVERAGE" => values.iter().sum::<f64>() / values.len() as f64,
            "MIN" => values.into_iter().fold(f64::INFINITY, f64::min),
            _ => values.into_iter().fold(f64::NEG_INFINITY, f64::max),
        })
    }
}

pub fn sheet(document: &Value, tab_id: Option<&str>, range: Option<&str>) -> Result<Value, String> {
    let id = tab_id
        .or_else(|| document["active_tab"].as_str())
        .ok_or("select a tab")?;
    let tab = document["tabs"]
        .as_array()
        .and_then(|tabs| tabs.iter().find(|t| t["id"] == id))
        .ok_or("selected tab is unavailable")?;
    let range = range.map(str::to_owned).unwrap_or_else(|| {
        format!(
            "A1:{}",
            cell_name(
                tab["rows"].as_i64().unwrap_or(1),
                tab["columns"].as_i64().unwrap_or(1)
            )
        )
    });
    let (a, b) = range_bounds(&range)?;
    if b.0 > tab["rows"].as_i64().unwrap_or(0) || b.1 > tab["columns"].as_i64().unwrap_or(0) {
        return Err("range exceeds selected tab bounds".into());
    }
    let mut calc = Calculator::new(tab);
    let mut values = BTreeMap::new();
    let mut raw = BTreeMap::new();
    let mut matrix = Vec::new();
    for r in a.0..=b.0 {
        let mut row = Vec::new();
        for c in a.1..=b.1 {
            let name = cell_name(r, c);
            let value = calc.display(&name);
            row.push(value.clone());
            values.insert(name.clone(), value);
            if let Some(cell) = tab["cells"].get(&name) {
                raw.insert(name, cell.clone());
            }
        }
        matrix.push(row);
    }
    Ok(
        json!({"tab_id":id,"name":tab["name"],"range":range,"rows":tab["rows"],"columns":tab["columns"],"cells":raw,"values":values,"matrix":matrix}),
    )
}

pub fn series(matrix: &Value) -> Value {
    let rows = matrix.as_array().cloned().unwrap_or_default();
    let string = |v: &Value| {
        v.as_str().map(str::to_owned).unwrap_or_else(|| {
            if let Some(n) = v.as_f64() {
                if n == 0.0 {
                    "0".into()
                } else if n.abs() >= 1e21 || n.abs() < 1e-6 {
                    let s = format!("{n:e}");
                    let (a, b) = s.split_once('e').unwrap();
                    format!("{a}e{}{b}", if b.starts_with('-') { "" } else { "+" })
                } else {
                    n.to_string()
                }
            } else {
                v.to_string()
            }
        })
    };
    let headers: Vec<_> = rows
        .first()
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .skip(1)
        .enumerate()
        .map(|(i, v)| {
            if v == "" || v.as_f64() == Some(0.0) || v.is_null() {
                format!("Column {}", i + 1)
            } else {
                string(v)
            }
        })
        .collect();
    let rows: Vec<_> = rows.iter().skip(1).filter_map(Value::as_array).map(|row| json!({
        "label": row.first().map(&string).unwrap_or_default(),
        "values": row.iter().skip(1).map(|v| {
            if v.is_number() { v.clone() } else if let Some(s) = v.as_str().filter(|s| !s.contains(['e','E']) && numeric_literal(js_trim(s))) { js_trim(s).parse::<f64>().ok().filter(|n| n.is_finite()).map_or(Value::Null, |n| json!(n)) } else { Value::Null }
        }).collect::<Vec<_>>()
    })).collect();
    json!({"headers":headers,"rows":rows})
}

#[cfg(test)]
mod tests {
    use super::*;
    fn numbers(v: Value) -> Value {
        match v {
            Value::Number(n) => json!(n.as_f64().unwrap()),
            Value::Array(a) => Value::Array(a.into_iter().map(numbers).collect()),
            Value::Object(o) => {
                Value::Object(o.into_iter().map(|(k, v)| (k, numbers(v))).collect())
            }
            v => v,
        }
    }
    #[test]
    fn artifact_shared_computed_fixtures() {
        let fixtures: Value =
            serde_json::from_str(include_str!("../tests/fixtures/artifact-computed.json")).unwrap();
        for f in fixtures.as_array().unwrap() {
            let mut cells = serde_json::Map::new();
            for (name, value) in f["cells"].as_object().into_iter().flatten() {
                cells.insert(name.clone(), json!({"value":value}));
            }
            match f["generated"].as_str() {
                Some("unary_limit") => {
                    cells.insert(
                        "A1".into(),
                        json!({"value":format!("={}1","+".repeat(201))}),
                    );
                }
                Some("dependency_limit") => {
                    for r in 1..=200 {
                        cells.insert(format!("A{r}"),json!({"value":if r==200 { "=+1".into() } else { format!("=A{}",r+1) }}));
                    }
                }
                Some("operation_limit") => {
                    cells.insert("AZ200".into(),json!({"value":"=SUM(A1:AZ190,A1:AZ190,A1:AZ190,A1:AZ190,A1:AZ190,A1:AZ190)"}));
                }
                _ => {}
            }
            let document = json!({"active_tab":"t","tabs":[{"id":"t","name":"Fixture","rows":f["rows"],"columns":f["columns"],"cells":cells}]});
            if f["invalid"] == true {
                assert!(crate::artifacts::validate_document("sheet", &document).is_err());
                continue;
            }
            crate::artifacts::validate_document("sheet", &document).unwrap();
            let result = sheet(&document, Some("t"), f["range"].as_str());
            if f["error"] == true {
                assert!(result.is_err(), "{}", f["name"]);
            } else {
                let data = result.unwrap();
                assert_eq!(
                    numbers(data["matrix"].clone()),
                    numbers(f["matrix"].clone()),
                    "{}",
                    f["name"]
                );
                if f.get("series").is_some() {
                    assert_eq!(
                        numbers(series(&data["matrix"])),
                        numbers(f["series"].clone())
                    );
                }
            }
        }
    }
}
