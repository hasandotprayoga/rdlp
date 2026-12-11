//! YouTube JS challenges (`n` throttling parameter and `signatureCipher`),
//! solved with yt-dlp's EJS solver scripts run by deno / node / bun
//! (port of `jsc/_builtin/ejs.py`).
//!
//! Embedded scripts (from https://github.com/yt-dlp/ejs):
//! - `ejs_core.js`: `yt.solver.core.js` v0.9.0, Unlicense.
//! - `ejs_lib.min.js`: `yt.solver.lib.min.js` v0.8.0, Unlicense; bundles
//!   meriyah (ISC) and astring (MIT), whose license texts are kept in its header.

use crate::client::Client;
use crate::error::{Error, Result};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex};

const LIB: &str = include_str!("ejs_lib.min.js");
const CORE: &str = include_str!("ejs_core.js");

/// Glue between the lib and core scripts (same as yt-dlp's `_construct_stdin`).
const SHIM: &str = r#"
function require(name) {
  const result = (lib?.lib ?? lib)[name];
  if (!result) { throw `Missing library: ${name}`; }
  return result;
}
if (typeof structuredClone !== "function") {
  function structuredClone(x) { return JSON.parse(JSON.stringify(x)); }
}
"#;

/// A downloaded player JS with its solved challenges, cached for the process.
pub struct Player {
    pub sts: Option<u64>,
    code: String,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    /// Output of a previous solver run; much faster to re-use than the raw player.
    preprocessed: Option<String>,
    n: HashMap<String, String>,
    /// Signature length -> permutation of input indices.
    sig: HashMap<usize, Vec<usize>>,
}

static PLAYERS: LazyLock<Mutex<HashMap<String, Arc<Player>>>> = LazyLock::new(Default::default);

/// Download (or reuse) the player at `url`.
pub async fn load_player(c: &Client, url: &str) -> Result<Arc<Player>> {
    if let Some(p) = PLAYERS.lock().unwrap().get(url) {
        return Ok(p.clone());
    }
    let code = c.get_text(url).await?;
    let sts = signature_timestamp(&code);
    c.debug(&format!("[youtube] player {url} sts={sts:?}"));
    let p = Arc::new(Player { sts, code, state: Mutex::default() });
    Ok(PLAYERS.lock().unwrap().entry(url.to_string()).or_insert(p).clone())
}

/// `signatureTimestamp:20796001` (or `sts:...`) in the player JS.
pub fn signature_timestamp(code: &str) -> Option<u64> {
    for key in ["signatureTimestamp", "sts"] {
        let mut rest = code;
        while let Some(i) = rest.find(key) {
            let after = rest[i + key.len()..].trim_start();
            if let Some(v) = after.strip_prefix(':') {
                let v = v.trim_start();
                let digits: String = v.chars().take_while(char::is_ascii_digit).collect();
                if (5..=8).contains(&digits.len()) {
                    return digits.parse().ok();
                }
            }
            rest = &rest[i + key.len()..];
        }
    }
    None
}

/// The sig challenge for a given length: the characters `0..len`.
fn sig_probe(len: usize) -> String {
    (0..len as u32).filter_map(char::from_u32).collect()
}

/// Apply a solved permutation to an encrypted signature.
pub fn apply_sig_spec(s: &str, spec: &[usize]) -> Option<String> {
    let chars: Vec<char> = s.chars().collect();
    spec.iter().map(|&i| chars.get(i).copied()).collect()
}

impl Player {
    pub fn n(&self, challenge: &str) -> Option<String> {
        self.state.lock().unwrap().n.get(challenge).cloned()
    }

    pub fn sig(&self, s: &str) -> Option<String> {
        let st = self.state.lock().unwrap();
        apply_sig_spec(s, st.sig.get(&s.chars().count())?)
    }

    /// Solve every `n` challenge and signature length not solved yet, in one
    /// JS runtime invocation.
    pub async fn solve(&self, c: &Client, n: &[String], sig_lens: &[usize]) -> Result<()> {
        let (todo_n, todo_sig, pre) = {
            let st = self.state.lock().unwrap();
            let mut tn: Vec<&String> = n.iter().filter(|x| !st.n.contains_key(*x)).collect();
            tn.sort();
            tn.dedup();
            let mut ts: Vec<usize> = sig_lens.iter().copied().filter(|l| !st.sig.contains_key(l)).collect();
            ts.sort_unstable();
            ts.dedup();
            (tn, ts, st.preprocessed.clone())
        };
        if todo_n.is_empty() && todo_sig.is_empty() {
            return Ok(());
        }
        let mut requests = Vec::new();
        if !todo_n.is_empty() {
            requests.push(json!({"type": "n", "challenges": todo_n}));
        }
        if !todo_sig.is_empty() {
            let probes: Vec<String> = todo_sig.iter().map(|&l| sig_probe(l)).collect();
            requests.push(json!({"type": "sig", "challenges": probes}));
        }
        let input = match &pre {
            Some(p) => json!({"type": "preprocessed", "preprocessed_player": p, "requests": requests}),
            None => json!({"type": "player", "player": self.code, "requests": requests, "output_preprocessed": true}),
        };
        let script = format!("{LIB}\n{SHIM}\n{CORE}\nconsole.log(JSON.stringify(jsc.default({input})));\n");
        let t = std::time::Instant::now();
        let out = crate::js::run(c, &script).await?;
        c.debug(&format!("[youtube] solved JS challenges in {:?}", t.elapsed()));
        let line = out.lines().rev().find(|l| l.starts_with('{')).unwrap_or("");
        let v: Value = serde_json::from_str(line).map_err(|e| Error::Other(format!("JS challenge solver: bad output ({e})")))?;
        if v["type"] != "result" {
            return Err(Error::Other(format!("JS challenge solver: {}", v["error"].as_str().unwrap_or("unknown error"))));
        }
        let mut st = self.state.lock().unwrap();
        if let Some(p) = v["preprocessed_player"].as_str() {
            st.preprocessed = Some(p.to_string());
        }
        for (req, resp) in requests.iter().zip(v["responses"].as_array().map(Vec::as_slice).unwrap_or(&[])) {
            if resp["type"] != "result" {
                c.warn(&format!("[youtube] {} challenge solving failed: {}", req["type"], resp["error"].as_str().unwrap_or("?")));
                continue;
            }
            let Some(data) = resp["data"].as_object() else { continue };
            for (k, val) in data {
                let Some(val) = val.as_str() else { continue };
                if req["type"] == "n" {
                    st.n.insert(k.clone(), val.to_string());
                } else {
                    st.sig.insert(k.chars().count(), val.chars().map(|ch| ch as usize).collect());
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sts() {
        assert_eq!(signature_timestamp("a={sts:x};b={signatureTimestamp:20796001,c:1}"), Some(20796001));
        assert_eq!(signature_timestamp("x,sts: 19876,"), Some(19876));
        assert_eq!(signature_timestamp("nothing"), None);
    }

    #[test]
    fn sig_spec() {
        assert_eq!(sig_probe(3), "\u{0}\u{1}\u{2}");
        assert_eq!(apply_sig_spec("abcd", &[3, 0, 2]).as_deref(), Some("dac"));
        assert_eq!(apply_sig_spec("ab", &[5]), None);
    }
}
