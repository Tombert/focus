//! Rich-text notes.
//!
//! OmniFocus stores notes as styled runs:
//!
//! ```xml
//! <note><text><p><run><style><value key="font-weight">9</value></style><lit>Bold</lit></run>…</p></text></note>
//! ```
//!
//! The database keeps the plain text in `note` (search, the note icon, imports) and, only
//! when a note has formatting, the original `<text>…</text>` XML in `rt`. Untouched notes
//! therefore go back to the server byte-for-byte equivalent.
//!
//! The UI edits a simpler JSON form, a list of paragraphs:
//!
//! ```json
//! [{ "r": [{ "t": "Bold", "b": 1 }, { "t": " and a ", "x": "<value key=\"font-family\">Menlo</value>" },
//!          { "t": "link", "a": "https://…" }], "ps": "<style>…</style>" }]
//! ```
//!
//! `b`/`i`/`u`/`s`/`a` are the styles the editor understands. Everything else (fonts, colours,
//! paragraph styles, attachments) rides along as opaque XML in `x`, `ps` and `att`, so editing
//! a note here never strips formatting that another client added.

use crate::ofocus::{esc, note_to_plain, parse_xml, El};
use serde_json::{json, Map, Value};

const KNOWN: &[&str] = &["font-weight", "font-italic", "underline-style", "strikethrough-style", "link"];

/// Does this `<note>` element carry anything that plain text would lose?
fn is_rich(el: &El) -> bool {
    if el.name == "style" || el.name == "cell" || el.name == "attachment" {
        return true;
    }
    if el.name == "lit" && !el.children.is_empty() {
        return true;
    }
    el.children.iter().any(is_rich)
}

/// From an OmniFocus `<note>` element: (plain text, rich XML if it has formatting).
pub fn from_note(note: &El) -> (String, Option<String>) {
    let plain = note_to_plain(note);
    match note.child("text") {
        Some(text) if is_rich(text) => {
            let mut xml = String::new();
            text.write(&mut xml);
            (plain, Some(xml))
        }
        _ => (plain, None),
    }
}

/// Write the `<note>` element for a row: the rich XML when it still matches the plain text
/// (a plain-text edit elsewhere wins over stale formatting), otherwise plain paragraphs.
pub fn write_note(plain: &str, rt: Option<&str>, out: &mut String) {
    if let Some(rt) = rt.filter(|x| plain_of(x).as_deref() == Some(plain)) {
        out.push_str("<note>");
        out.push_str(rt);
        out.push_str("</note>");
        return;
    }
    crate::ofocus::plain_to_note(plain, out);
}

fn plain_of(rt: &str) -> Option<String> {
    let text = parse_xml(rt).ok()?;
    Some(note_to_plain(&El { name: "note".into(), children: vec![text], ..Default::default() }))
}

fn flag(v: &str) -> bool {
    let v = v.trim();
    !(v.is_empty() || v == "0" || v == "no" || v == "none" || v == "false")
}

/// Rich XML → editor JSON. None if it doesn't parse or doesn't match the plain text.
pub fn to_json(plain: &str, rt: Option<&str>) -> Option<Value> {
    let rt = rt?;
    if plain_of(rt).as_deref() != Some(plain) {
        return None;
    }
    let text = parse_xml(rt).ok()?;
    let mut paras = Vec::new();
    for p in text.children.iter().filter(|c| c.name == "p") {
        let mut para = Map::new();
        let mut runs = Vec::new();
        for c in &p.children {
            match c.name.as_str() {
                "style" => {
                    let mut x = String::new();
                    c.write(&mut x);
                    para.insert("ps".into(), json!(x));
                }
                "run" => runs.push(run_json(c)),
                // A bare <lit> directly in <p> (seen in some exports).
                "lit" => runs.push(run_json(&El { name: "run".into(), children: vec![c.clone()], ..Default::default() })),
                _ => {}
            }
        }
        para.insert("r".into(), Value::Array(runs));
        paras.push(Value::Object(para));
    }
    Some(Value::Array(paras))
}

fn run_json(run: &El) -> Value {
    let mut r = Map::new();
    let mut text = String::new();
    for c in &run.children {
        match c.name.as_str() {
            "style" => {
                let mut extra = String::new();
                for v in &c.children {
                    let key = v.attr("key").unwrap_or("");
                    match (v.name.as_str(), key) {
                        ("value", "font-weight") => {
                            if v.text.trim().parse::<i32>().map(|w| w > 6).unwrap_or(v.text.contains("bold")) {
                                r.insert("b".into(), json!(1));
                            }
                        }
                        ("value", "font-italic") if flag(&v.text) => {
                            r.insert("i".into(), json!(1));
                        }
                        ("value", "underline-style") if flag(&v.text) => {
                            r.insert("u".into(), json!(1));
                        }
                        ("value", "strikethrough-style") if flag(&v.text) => {
                            r.insert("s".into(), json!(1));
                        }
                        ("value", "link") if !v.text.trim().is_empty() => {
                            r.insert("a".into(), json!(v.text.trim()));
                        }
                        ("value", k) if KNOWN.contains(&k) => {} // explicitly off
                        _ => v.write(&mut extra),
                    }
                }
                if !extra.is_empty() {
                    r.insert("x".into(), json!(extra));
                }
            }
            "lit" => {
                text.push_str(&c.text);
                if !c.children.is_empty() {
                    // Attachment (or other embedded object): keep it whole, show its name.
                    let mut raw = String::new();
                    c.write(&mut raw);
                    let name = c.children.iter().find_map(|k| k.attr("name").or_else(|| k.attr("href"))).unwrap_or("attachment");
                    r.insert("att".into(), json!(raw));
                    r.insert("an".into(), json!(name));
                }
            }
            _ => {}
        }
    }
    r.insert("t".into(), json!(text));
    Value::Object(r)
}

/// Editor JSON → (plain text, rich XML or None when nothing is formatted).
pub fn from_json(v: &Value) -> (String, Option<String>) {
    let empty = vec![];
    let paras = v.as_array().unwrap_or(&empty);
    let mut plain = Vec::new();
    let mut xml = String::from("<text>");
    let mut rich = false;
    for p in paras {
        let mut line = String::new();
        xml.push_str("<p>");
        if let Some(ps) = p.get("ps").and_then(|x| x.as_str()).filter(|x| valid(x)) {
            xml.push_str(ps);
            rich = true;
        }
        let runs = p.get("r").and_then(|r| r.as_array()).unwrap_or(&empty);
        for run in runs {
            let t = run.get("t").and_then(|x| x.as_str()).unwrap_or("");
            let att = run.get("att").and_then(|x| x.as_str()).filter(|x| valid(x));
            if t.is_empty() && att.is_none() {
                continue;
            }
            let on = |k: &str| run.get(k).map(|x| x.as_bool().unwrap_or(x.as_i64().unwrap_or(0) != 0)).unwrap_or(false);
            let mut style = String::new();
            if on("b") {
                style.push_str(r#"<value key="font-weight">9</value>"#);
            }
            if on("i") {
                style.push_str(r#"<value key="font-italic">yes</value>"#);
            }
            if on("u") {
                style.push_str(r#"<value key="underline-style">single</value>"#);
            }
            if on("s") {
                style.push_str(r#"<value key="strikethrough-style">single</value>"#);
            }
            if let Some(a) = run.get("a").and_then(|x| x.as_str()).filter(|a| !a.trim().is_empty()) {
                style.push_str(r#"<value key="link">"#);
                esc(a.trim(), &mut style);
                style.push_str("</value>");
            }
            if let Some(x) = run.get("x").and_then(|x| x.as_str()).filter(|x| valid(&format!("<style>{x}</style>"))) {
                style.push_str(x);
            }
            xml.push_str("<run>");
            if !style.is_empty() {
                rich = true;
                xml.push_str("<style>");
                xml.push_str(&style);
                xml.push_str("</style>");
            }
            if let Some(att) = att {
                rich = true;
                xml.push_str(att);
                if let Ok(el) = parse_xml(att) {
                    line.push_str(&el.text);
                }
            } else {
                xml.push_str("<lit>");
                esc(t, &mut xml);
                xml.push_str("</lit>");
                line.push_str(t);
            }
            xml.push_str("</run>");
        }
        xml.push_str("</p>");
        plain.push(line);
    }
    xml.push_str("</text>");
    // Trailing empty paragraphs are editor noise.
    while plain.len() > 1 && plain.last().is_some_and(|l| l.is_empty()) && !rich {
        plain.pop();
    }
    let plain = plain.join("\n");
    let plain = if plain.trim().is_empty() && !rich { String::new() } else { plain };
    (plain.clone(), rich.then(|| xml).filter(|x| plain_of(x).as_deref() == Some(plain.as_str())))
}

/// Opaque fragments from the client must at least be well-formed XML.
fn valid(x: &str) -> bool {
    parse_xml(x).is_ok()
}
