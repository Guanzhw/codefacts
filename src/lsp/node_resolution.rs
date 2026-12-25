//! Optional diagnostic for a missing TypeScript base config. Keep the
//! original project answers and never persist alternate compiler options.
use super::{path_from_file_uri, LspDocument, LspPosition, LspSession};
use serde_json::{json, Value};
use std::time::{Duration, Instant};
#[derive(Default)]
pub(crate) struct Diagnostic {
    pub config: Option<Value>,
    pub eligible: usize,
    pub checked: usize,
    pub examples: Vec<(String, u32, u32)>,
}
fn path(doc: &LspDocument) -> Option<String> {
    let p = path_from_file_uri(&doc.uri)?;
    let file = p.to_str()?;
    #[cfg(windows)]
    let file = file
        .strip_prefix(r"\\?\")
        .unwrap_or(file)
        .replace('\\', "/");
    Some(file.to_owned())
}
fn request(server: &mut LspSession, stop: Instant, cmd: &str, args: Value) -> Option<Value> {
    if Instant::now() >= stop {
        return None;
    }
    let params = json!({"command":"typescript.tsserverRequest","arguments":[cmd,args,{"executionTarget":0,"expectsResult":true}]});
    let saved = server.deadline;
    server.deadline = stop;
    let answer = server.request("workspace/executeCommand", params);
    server.deadline = saved;
    let mut r = answer.ok()?;
    (r["type"] == "response" && r["command"] == cmd && r["success"] == true)
        .then(|| r["body"].take())
}
impl Diagnostic {
    pub(super) fn run(
        &mut self,
        server: &mut LspSession,
        initialize: &Value,
        docs: &[LspDocument],
        pos: LspPosition,
        width: u32,
        unresolved: &[(&LspDocument, u32, u32)],
    ) {
        if unresolved.is_empty()
            || self.config.is_none()
            || !initialize
                .pointer("/capabilities/executeCommandProvider/commands")
                .and_then(Value::as_array)
                .is_some_and(|a| a.iter().any(|s| s == "typescript.tsserverRequest"))
        {
            return;
        }
        let Some(stop) = server
            .review_deadline()
            .map(|d| d.min(Instant::now() + Duration::from_millis(1400)))
        else {
            return;
        };
        let Some(selected) = docs.first().and_then(path) else {
            return;
        };
        let Some(roots) = docs
            .iter()
            .map(|d| Some(json!({"fileName":path(d)?})))
            .collect::<Option<Vec<_>>>()
        else {
            return;
        };
        let project = format!("{selected}.codefacts-{}.tsproj", std::process::id());
        let opts = json!({"projectFileName":project,"rootFiles":roots,"typeAcquisition":{"enable":false},"options":{
          "module":"commonjs","moduleResolution":"node","target":"es2018","strict":true,"noEmit":true,"allowJs":true,"types":[]
        }});
        // This is the last lookup in a single-use server process. It has no
        // file on disk. Server termination also closes this project.
        if request(server, stop, "openExternalProject", opts).is_none() {
            return;
        }
        for &(doc, line, col) in unresolved.iter().take(8) {
            let Some(file) = path(doc) else { break };
            let query = json!({"file":file,"line":line+1,"offset":col+1,"projectFileName":project});
            let Some(items) = request(server, stop, "definition", query) else {
                break;
            };
            self.checked += 1;
            let Some([d]) = items.as_array().map(Vec::as_slice) else {
                continue;
            };
            if d["file"] == selected
                && d["start"]["line"] == pos.line + 1
                && d["end"]["line"] == pos.line + 1
                && d["start"]["offset"] == pos.character + 1
                && d["end"]["offset"] == pos.character + width + 1
            {
                self.examples.push((doc.relative.clone(), line, col));
            }
        }
    }
}
