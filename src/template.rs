//! Output filename templates: `%(title)s [%(id)s].%(ext)s`.
//!
//! Supports `%(field)s`, `%(field)d`, `%(field)05d`, `%(field).50s` (max chars)
//! and `%(field|default)s`. Path separators in the template are kept; values
//! are sanitized.

use crate::info::{Format, Info};
use crate::utils::{sanitize_filename, truncate_bytes};
use regex_lite::Regex;
use serde_json::Value;
use std::sync::LazyLock;

static RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"%\((?P<key>[A-Za-z_]+)(?:\|(?P<def>[^)]*))?\)(?P<flags>0?)(?P<width>\d*)(?:\.(?P<prec>\d+))?(?P<conv>[sdf])").unwrap());

pub fn render(template: &str, info: &Info, selected: &[Format], ext: &str) -> String {
    let v = serde_json::to_value(info).unwrap_or(Value::Null);
    let first = selected.first();
    let get = |key: &str| -> Option<Value> {
        Some(match key {
            "ext" => Value::from(ext),
            "format_id" => Value::from(selected.iter().map(|f| f.format_id.as_str()).collect::<Vec<_>>().join("+")),
            "height" => Value::from(selected.iter().filter_map(|f| f.height).max()?),
            "width" => Value::from(selected.iter().filter_map(|f| f.width).max()?),
            "resolution" => Value::from(first?.resolution()),
            "fps" => Value::from(first?.fps?),
            "vcodec" => Value::from(first?.vcodec.clone()?),
            _ => match v.get(key)? {
                Value::Null => return None,
                x => x.clone(),
            },
        })
    };
    let out = RE.replace_all(template, |c: &regex_lite::Captures| {
        let key = &c["key"];
        let val = get(key);
        let conv = &c["conv"];
        let s = match (&val, conv) {
            (None, _) => c.name("def").map(|d| d.as_str().to_string()).unwrap_or_else(|| "NA".into()),
            (Some(v), "d") => {
                let n = v.as_f64().unwrap_or(0.0) as i64;
                let w: usize = c["width"].parse().unwrap_or(0);
                if &c["flags"] == "0" { format!("{n:0w$}") } else { format!("{n:w$}") }
            }
            (Some(v), "f") => format!("{}", v.as_f64().unwrap_or(0.0)),
            (Some(Value::String(s)), _) => s.clone(),
            (Some(v), _) => v.to_string(),
        };
        let s = match c.name("prec").and_then(|p| p.as_str().parse::<usize>().ok()) {
            Some(n) => s.chars().take(n).collect(),
            None => s,
        };
        let s = if key == "title" || key == "description" {
            // keep file names well under common 255-byte limits
            truncate_bytes(&s, 180).to_string()
        } else {
            s
        };
        sanitize_filename(&s)
    });
    out.into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn basic() {
        let info = Info { id: "abc".into(), title: "Hello / World".into(), view_count: Some(7), ..Default::default() };
        let f = Format { format_id: "22".into(), height: Some(720), ..Default::default() };
        assert_eq!(render("%(title)s [%(id)s].%(ext)s", &info, &[f.clone()], "mp4"), "Hello ⧸ World [abc].mp4");
        assert_eq!(render("%(uploader|anon)s-%(view_count)03d-%(height)sp", &info, &[f], "mp4"), "anon-007-720p");
    }
}
