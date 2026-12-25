//! Restrict Git to local object reads. Never invoke diff, textconv, a clean
//! filter or lazy fetch. Drain both pipes concurrently under a shared deadline.
use super::*;
use std::io::{Read, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::thread;

pub(super) fn read(
    root: &Path,
    args: &[&str],
    input: Vec<u8>,
    cap: usize,
    deadline: Instant,
) -> Result<Vec<u8>> {
    let fail = || {
        issue("cannot read local Git HEAD. Use the trusted checkout root and Git with --no-lazy-fetch, or supply a full-index patch")
    };
    let mut cmd = Command::new("git");
    for (key, _) in std::env::vars_os() {
        if key
            .to_string_lossy()
            .to_ascii_uppercase()
            .starts_with("GIT_")
        {
            cmd.env_remove(key);
        }
    }
    let mut child = cmd
        .current_dir(root)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env(
            "GIT_CONFIG_GLOBAL",
            if cfg!(windows) { "NUL" } else { "/dev/null" },
        )
        .args([
            "--no-pager",
            "--no-optional-locks",
            "--no-replace-objects",
            "--no-lazy-fetch",
            "-c",
            "core.fsmonitor=false",
        ])
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| fail())?;
    let mut writer = child.stdin.take().ok_or_else(fail)?;
    let stdout = child.stdout.take().ok_or_else(fail)?;
    let tx = thread::spawn(move || writer.write_all(&input));
    let rx = thread::spawn(move || {
        let mut bytes = Vec::new();
        stdout.take(cap as u64 + 1).read_to_end(&mut bytes)?;
        std::io::Result::Ok(bytes)
    });
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(2)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(issue("Git HEAD read timed out or failed"));
            }
        }
    };
    let bytes = rx.join().map_err(|_| fail())?.map_err(|_| fail())?;
    tx.join().map_err(|_| fail())?.map_err(|_| fail())?;
    if bytes.len() > cap {
        return Err(issue(
            "Git output limit reached. Narrow the review or provide a patch",
        ));
    }
    if !status.success() {
        return Err(fail());
    }
    Ok(bytes)
}

pub(super) fn head(root: &Path, deadline: Instant) -> Result<String> {
    let bytes = read(
        root,
        &["rev-parse", "--show-prefix", "--verify", "HEAD^{commit}"],
        vec![],
        512,
        deadline,
    )?;
    let hash = bytes
        .strip_prefix(b"\n")
        .or_else(|| bytes.strip_prefix(b"\r\n"))
        .ok_or_else(|| issue("changes=HEAD requires the Git checkout root"))?;
    let s = std::str::from_utf8(hash)
        .map_err(|_| issue("invalid Git HEAD"))?
        .trim_end();
    if !matches!(s.len(), 40 | 64) || !s.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(issue("invalid Git HEAD"));
    }
    Ok(s.into())
}

pub(super) fn originals(root: &Path, ids: &[&str], deadline: Instant) -> Result<Vec<String>> {
    if ids.is_empty() {
        return Ok(vec![]);
    }
    let mut input = ids.join("\n");
    input.push('\n');
    let out = read(
        root,
        &["cat-file", "--batch"],
        input.into_bytes(),
        SIDE + 128 * ids.len(),
        deadline,
    )?;
    let mut data = out.as_slice();
    let mut files = Vec::new();
    let mut size = 0;
    let bad = || issue("cannot verify the original Git blob");
    for id in ids {
        let len = data.iter().position(|&b| b == b'\n').ok_or_else(bad)?;
        let header = std::str::from_utf8(&data[..len]).map_err(|_| bad())?;
        let n = header
            .strip_prefix(&format!("{id} blob "))
            .and_then(|s| s.parse::<usize>().ok())
            .ok_or_else(bad)?;
        if n > FILE || size + n > SIDE {
            return Err(limit());
        }
        size += n;
        data = &data[len + 1..];
        if data.get(n) != Some(&b'\n') || parse::blob(&data[..n], id.len()) != *id {
            return Err(bad());
        }
        let text = std::str::from_utf8(&data[..n]).map_err(|_| issue("non UTF-8 Git source"))?;
        check(text)?;
        files.push(text.replace("\r\n", "\n"));
        data = &data[n + 1..]
    }
    if !data.is_empty() {
        return Err(bad());
    }
    Ok(files)
}
