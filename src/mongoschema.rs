//! Fake documents for MongoDB apps. MongoDB holds no schema, so it is read from the
//! code: mongoose `new Schema({...})` definitions and `mongoose.model('Name', schema)`.
//! Each field's type, enum and `ref` drive the generated values; referenced
//! collections are filled first so references point at real documents.

use regex::Regex;
use std::collections::BTreeMap;
use std::path::Path;

#[derive(Debug, Clone, PartialEq)]
pub enum Kind {
    Str,
    Num,
    Date,
    Bool,
    Ref(String),
    Enum(Vec<String>),
    Array,
    Other,
}

#[derive(Debug, Clone)]
pub struct Model {
    pub name: String,
    pub collection: String,
    pub fields: Vec<(String, Kind)>,
}

/// Text between the bracket at `open` and its partner (strings and comments aware enough).
fn balanced(text: &str, open: usize) -> Option<&str> {
    let bytes = text.as_bytes();
    let (o, c) = (bytes[open], if bytes[open] == b'{' { b'}' } else { b']' });
    let mut depth = 0i32;
    let mut quote: Option<u8> = None;
    for (i, &b) in bytes.iter().enumerate().skip(open) {
        if let Some(q) = quote {
            if b == q && bytes[i - 1] != b'\\' {
                quote = None;
            }
            continue;
        }
        match b {
            b'"' | b'\'' | b'`' => quote = Some(b),
            _ if b == o => depth += 1,
            _ if b == c => {
                depth -= 1;
                if depth == 0 {
                    return Some(&text[open + 1..i]);
                }
            }
            _ => {}
        }
    }
    None
}

/// Top-level `key: value` pairs of an object body.
fn pairs(body: &str) -> Vec<(String, String)> {
    let mut out = vec![];
    let (mut depth, mut start) = (0i32, 0usize);
    let mut quote: Option<char> = None;
    let chars: Vec<(usize, char)> = body.char_indices().collect();
    let mut parts = vec![];
    for (idx, &(i, ch)) in chars.iter().enumerate() {
        if let Some(q) = quote {
            if ch == q && (idx == 0 || chars[idx - 1].1 != '\\') {
                quote = None;
            }
            continue;
        }
        match ch {
            '"' | '\'' | '`' => quote = Some(ch),
            '{' | '[' | '(' => depth += 1,
            '}' | ']' | ')' => depth -= 1,
            ',' if depth == 0 => {
                parts.push(&body[start..i]);
                start = i + 1;
            }
            _ => {}
        }
    }
    parts.push(&body[start..]);
    let key_re = Regex::new(
        r#"^\s*(?://[^\n]*\n\s*)*["']?([A-Za-z_$][A-Za-z0-9_$]*)["']?\s*:\s*([\s\S]*)$"#,
    )
    .unwrap();
    for p in parts {
        if let Some(c) = key_re.captures(p) {
            out.push((c[1].to_string(), c[2].trim().to_string()));
        }
    }
    out
}

fn kind_of(value: &str) -> Kind {
    let v = value.trim();
    if v.starts_with('[') {
        return Kind::Array;
    }
    let (ty, enum_vals, reference) = if v.starts_with('{') {
        let body = balanced(v, 0).unwrap_or("");
        let p = pairs(body);
        let get = |k: &str| p.iter().find(|(key, _)| key == k).map(|(_, v)| v.clone());
        let enums = get("enum").map(|e| {
            Regex::new(r#"["']([^"']+)["']"#)
                .unwrap()
                .captures_iter(&e)
                .map(|c| c[1].to_string())
                .collect::<Vec<_>>()
        });
        let reference = get("ref").and_then(|r| {
            Regex::new(r#"["']([^"']+)["']"#)
                .unwrap()
                .captures(&r)
                .map(|c| c[1].to_string())
        });
        if get("type").is_none() && enums.is_none() {
            return Kind::Other; // nested sub-document: left out
        }
        (get("type").unwrap_or_default(), enums, reference)
    } else {
        (v.to_string(), None, None)
    };
    if let Some(r) = reference {
        return Kind::Ref(r);
    }
    if let Some(e) = enum_vals.filter(|e| !e.is_empty()) {
        return Kind::Enum(e);
    }
    let t = ty.trim();
    if t.starts_with('[') {
        Kind::Array
    } else if t.ends_with("String") {
        Kind::Str
    } else if t.ends_with("Number") || t.ends_with("Decimal128") {
        Kind::Num
    } else if t.ends_with("Date") {
        Kind::Date
    } else if t.ends_with("Boolean") {
        Kind::Bool
    } else {
        Kind::Other
    }
}

fn plural(name: &str) -> String {
    let n = name.to_lowercase();
    if n.ends_with('s') {
        n
    } else if n.ends_with('y') && !n.ends_with("ay") && !n.ends_with("ey") && !n.ends_with("oy") {
        format!("{}ies", &n[..n.len() - 1])
    } else {
        format!("{n}s")
    }
}

/// Every mongoose model defined in the service's code.
pub fn models(dir: &Path) -> Vec<Model> {
    let schema_re = Regex::new(r"(?:const|let|var)\s+([A-Za-z_$][A-Za-z0-9_$]*)\s*(?::[^=]+)?=\s*new\s+(?:mongoose\.)?Schema(?:<[^>]*>)?\s*\(\s*\{").unwrap();
    let model_re = Regex::new(
        r#"model\s*(?:<[^>]*>)?\s*\(\s*["']([A-Za-z0-9_]+)["']\s*,\s*([A-Za-z_$][A-Za-z0-9_$]*)"#,
    )
    .unwrap();
    let mut out = vec![];
    for e in walkdir::WalkDir::new(dir)
        .max_depth(8)
        .into_iter()
        .filter_map(|e| e.ok())
    {
        let p = e.path();
        if p.components().any(|c| {
            matches!(
                c.as_os_str().to_str(),
                Some("node_modules" | ".git" | "dist" | "build" | "test" | "tests")
            )
        }) {
            continue;
        }
        if !matches!(
            p.extension().and_then(|x| x.to_str()),
            Some("js" | "ts" | "mjs" | "cjs")
        ) {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(p) else {
            continue;
        };
        if !text.contains("Schema") {
            continue;
        }
        let mut schemas: BTreeMap<String, Vec<(String, Kind)>> = BTreeMap::new();
        for c in schema_re.captures_iter(&text) {
            let open = c.get(0).unwrap().end() - 1;
            if let Some(body) = balanced(&text, open) {
                let fields = pairs(body)
                    .into_iter()
                    .map(|(k, v)| (k, kind_of(&v)))
                    .filter(|(_, k)| *k != Kind::Other)
                    .collect();
                schemas.insert(c[1].to_string(), fields);
            }
        }
        for c in model_re.captures_iter(&text) {
            if let Some(fields) = schemas.get(&c[2]) {
                out.push(Model {
                    name: c[1].to_string(),
                    collection: plural(&c[1]),
                    fields: fields.clone(),
                });
            }
        }
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out.dedup_by(|a, b| a.name == b.name);
    out
}

fn js_value(field: &str, kind: &Kind, model: &str) -> String {
    let f = field.to_lowercase();
    match kind {
        Kind::Enum(v) => format!("{}[i % {}]", serde_json::to_string(v).unwrap(), v.len()),
        Kind::Ref(r) => format!(
            "(ids[{}] && ids[{}].length ? ids[{}][(i * 7919) % ids[{}].length] : null)",
            serde_json::to_string(r).unwrap(),
            serde_json::to_string(r).unwrap(),
            serde_json::to_string(r).unwrap(),
            serde_json::to_string(r).unwrap()
        ),
        Kind::Num => {
            if f.contains("age") {
                "18 + (i * 7) % 62".into()
            } else if f.contains("price") || f.contains("amount") {
                "100 + (i * 37) % 4900".into()
            } else {
                "(i * 13) % 1000".into()
            }
        }
        Kind::Date => {
            if f.contains("expire") || f.contains("due") {
                "new Date(Date.now() + (i % 90) * 86400000)".into()
            } else {
                "new Date(Date.now() - (i % 365) * 86400000)".into()
            }
        }
        Kind::Bool => "i % 3 !== 0".into(),
        Kind::Array => "[]".into(),
        Kind::Str => {
            if f.contains("email") {
                format!("'{}' + i + '@prodview.test'", model.to_lowercase())
            } else if f == "name" || f.ends_with("name") {
                "['Aarav','Diya','Kabir','Ananya','Liam','Emma','Noah','Mei'][i % 8] + ' ' + ['Sharma','Iyer','Khan','Patel','Smith','Garcia','Kim','Chen'][(i * 3) % 8]".into()
            } else if f.contains("phone") || f.contains("mobile") {
                "'+91-9' + String(100000000 + i * 7919 % 899999999)".into()
            } else if f.contains("password")
                || f.contains("hash")
                || f.contains("token")
                || f.contains("secret")
            {
                format!("'{}-' + i + '-' + Math.random().toString(36).slice(2)", f)
            } else if f.contains("url")
                || f.contains("image")
                || f.contains("avatar")
                || f.contains("photo")
            {
                format!("'https://example.test/{}/' + i", model.to_lowercase())
            } else {
                format!("'{} ' + i", f)
            }
        }
        Kind::Other => "null".into(),
    }
}

/// mongosh script: referenced models first, `rows` documents each, ids kept for refs.
pub fn script(models: &[Model], rows: u32) -> String {
    let mut order: Vec<&Model> = vec![];
    let mut pending: Vec<&Model> = models.iter().collect();
    while !pending.is_empty() {
        let ready: Vec<usize> = (0..pending.len())
            .filter(|&i| {
                pending[i].fields.iter().all(|(_, k)| match k {
                    Kind::Ref(r) => r == &pending[i].name || !pending.iter().any(|m| &m.name == r),
                    _ => true,
                })
            })
            .collect();
        let pick = if ready.is_empty() { vec![0] } else { ready };
        for i in pick.into_iter().rev() {
            order.push(pending.remove(i));
        }
    }
    let mut js = String::from("const ids = {}; const out = {};\n");
    for m in order {
        let doc = m
            .fields
            .iter()
            .map(|(k, kind)| {
                format!(
                    "{}: {}",
                    serde_json::to_string(k).unwrap(),
                    js_value(k, kind, &m.name)
                )
            })
            .collect::<Vec<_>>()
            .join(", ");
        js += &format!(
            "if (db.getCollection({c}).countDocuments() === 0) {{ const docs = []; for (let i = 1; i <= {rows}; i++) {{ docs.push({{ {doc} }}); }}\n  try {{ const r = db.getCollection({c}).insertMany(docs, {{ ordered: false }}); out[{c}] = Object.keys(r.insertedIds).length; }} catch (e) {{ out[{c}] = (e.result && e.result.insertedCount) || 0; }} }} else {{ out[{c}] = -1; }}\nids[{n}] = db.getCollection({c}).find({{}}, {{ _id: 1 }}).limit(500).toArray().map(d => d._id);\n",
            c = serde_json::to_string(&m.collection).unwrap(), n = serde_json::to_string(&m.name).unwrap(), rows = rows, doc = doc
        );
    }
    js += "print(JSON.stringify(out));\n";
    js
}
