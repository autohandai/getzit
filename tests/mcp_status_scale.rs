// Copy to tests/mcp_status_scale.rs in the PR checkout. Linux only.
// Uses the existing upstream test fixture and the real zit mcp executables.
#![cfg(target_os = "linux")]
mod common;

use common::Fixture;
use serde_json::{json, Value};
use std::{
    env, fs,
    io::{BufRead, BufReader, Write},
    path::{Path, PathBuf},
    process::{Child, ChildStdin, ChildStdout, Command, Stdio},
    time::Instant,
};
use zit::{accept, workspace::Strategy};

#[derive(Clone, Copy, Debug)]
struct Case {
    name: &'static str,
    changes: usize,
    reasons: usize,
    spaces: usize,
    summary: usize,
}

fn source(n: usize, r: usize) -> String {
    (0..r).map(|i| format!("pub fn f{i}() -> usize {{ {n} }}\n")).collect()
}

fn build(c: Case) -> Fixture {
    let f = Fixture::with_strategy(&[("seed.txt", "seed\n")], Strategy::Checkout);
    let base = f.repo.current().unwrap();
    // Match PR #1's real conflict construction: both sides add the same symbols.
    for i in 0..c.changes {
        let ws = f.workspace_from(Some(&base), &format!("agent-{i:06}"));
        let path = if c.reasons == 0 { format!("unique-{i:06}.txt") } else { "many.rs".to_string() };
        let body = if c.reasons == 0 { format!("change {i}\n") } else { source(i + 2, c.reasons) };
        fs::write(ws.path().join(path), body).unwrap();
        let opts = zit::change::Record {
            summary: (c.summary > 0).then(|| "ação \"\\\n".repeat(c.summary / 10 + 1)),
            ..Default::default()
        };
        let rec = zit::api::record(&f.repo, &ws.id, &opts, true).unwrap();
        assert!(rec.change.is_some());
    }
    if c.reasons > 0 {
        let landed = f.change_from(Some(&base), "integrator", &[("many.rs", &source(1, c.reasons))]);
        assert!(matches!(accept::accept(&f.repo, &landed.id).unwrap(), accept::Outcome::Accepted { .. }));
    }
    for i in 0..c.spaces {
        let ws = f.workspace(&format!("live-{i:06}"));
        // All live workspaces touch the same resource; deliberately generate overlaps.
        fs::write(ws.path().join("shared.txt"), format!("{i}\n")).unwrap();
    }
    f
}

fn cmd(bin: &Path, f: &Fixture) -> Command {
    let mut c = Command::new(bin);
    c.current_dir(f.root()).env("ZIT_HOME", f.dir.path().join("home")).env("ZIT_MATERIALISE", "checkout");
    c
}

fn cli(bin: &Path, f: &Fixture, args: &[&str]) -> Value {
    let o = cmd(bin, f).args(args).arg("--json").output().unwrap();
    assert!(o.status.success(), "CLI {args:?}: {}", String::from_utf8_lossy(&o.stderr));
    serde_json::from_slice(&o.stdout).unwrap()
}

struct Server {
    child: Child,
    input: ChildStdin,
    output: BufReader<ChildStdout>,
    id: u64,
}

impl Server {
    fn new(bin: &Path, f: &Fixture) -> Self {
        let mut child = cmd(bin, f)
            .arg("mcp")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap();
        let input = child.stdin.take().unwrap();
        let output = BufReader::new(child.stdout.take().unwrap());
        let mut s = Self { child, input, output, id: 0 };
        let (line, _) = s.request(
            "initialize",
            json!({"protocolVersion":"2025-06-18",
            "capabilities":{}, "clientInfo":{"name":"scale-bench","version":"1"}}),
        );
        assert_eq!(s.parse(&line)["result"]["serverInfo"]["name"], "zit");
        writeln!(s.input, "{}", json!({"jsonrpc":"2.0","method":"notifications/initialized"})).unwrap();
        s.input.flush().unwrap();
        s
    }
    fn request(&mut self, method: &str, params: Value) -> (Vec<u8>, f64) {
        self.id += 1;
        let request = json!({"jsonrpc":"2.0","id":self.id,"method":method,"params":params});
        let t = Instant::now();
        writeln!(self.input, "{request}").unwrap();
        self.input.flush().unwrap();
        let mut line = Vec::new();
        assert!(self.output.read_until(b'\n', &mut line).unwrap() > 0, "MCP closed stdout");
        let ms = t.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(line.last(), Some(&b'\n'));
        (line, ms)
    }
    fn parse(&self, line: &[u8]) -> Value {
        let v: Value = serde_json::from_slice(line).unwrap();
        assert_eq!(v["jsonrpc"], "2.0");
        assert_eq!(v["id"], self.id);
        assert!(v.get("error").is_none(), "{v}");
        v
    }
    fn call(&mut self, name: &str, args: Value) -> (Vec<u8>, f64) {
        self.request("tools/call", json!({"name":name,"arguments":args}))
    }
    fn mem(&self, key: &str) -> u64 {
        let status = fs::read_to_string(format!("/proc/{}/status", self.child.id())).unwrap();
        status.lines().find_map(|l| l.strip_prefix(key)).unwrap().split_whitespace().next().unwrap().parse().unwrap()
    }
    fn ping(&mut self) {
        let (line, _) = self.request("ping", json!({}));
        assert_eq!(self.parse(&line)["result"], json!({}));
    }
}
impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn payload(v: &Value) -> (&str, Value) {
    assert_eq!(v["result"]["isError"], false, "{v}");
    let s = v["result"]["content"][0]["text"].as_str().unwrap();
    (s, serde_json::from_str(s).unwrap())
}

fn unversioned(mut v: Value) -> Value {
    assert!(v.as_object_mut().unwrap().remove("schema").is_some());
    v
}

fn expected_brief(mut full: Value) -> Value {
    for row in full["changes"].as_array_mut().unwrap() {
        let mut omitted = 0;
        for p in ["/detail", "/merge/reasons"] {
            if let Some(a) = row.pointer_mut(p).and_then(Value::as_array_mut) {
                omitted = omitted.max(a.len().saturating_sub(3));
                a.truncate(3);
            }
        }
        if omitted > 0 {
            row["omitted"] = json!(omitted);
        }
    }
    full
}

fn validate_fixture(full: &Value, c: Case) {
    assert_eq!(full["changes"].as_array().unwrap().len(), c.changes);
    assert_eq!(full["workspaces"].as_array().unwrap().len(), c.spaces);
    if c.reasons > 0 {
        for r in full["changes"].as_array().unwrap() {
            assert_eq!(r["status"], "invalid");
            assert!(
                r["detail"].as_array().unwrap().len() >= c.reasons,
                "fixture did not produce enough conflicts for {}",
                r["id"]
            );
        }
    }
    if c.spaces > 1 {
        for r in full["workspaces"].as_array().unwrap() {
            assert!(r["overlaps"].as_array().unwrap().len() >= c.spaces - 1);
        }
    }
}

fn verify_show(bin: &Path, f: &Fixture, full: &Value) {
    let rows = full["changes"].as_array().unwrap();
    for row in rows.iter().take(2).chain(rows.last()) {
        let id = row["id"].as_str().unwrap();
        let mut s = Server::new(bin, f);
        let (line, _) = s.call("zit_show", json!({"change":id}));
        let v = s.parse(&line);
        let (_, shown) = payload(&v);
        assert_eq!(shown, unversioned(cli(bin, f, &["show", id])));
        assert_eq!(shown["id"], row["id"]);
        assert_eq!(shown["detail"], row["detail"]);
        s.ping();
    }
}

fn clear_memo(f: &Fixture) {
    let p = f.repo.home().join("cache/status");
    match fs::remove_dir_all(p) {
        Ok(()) => (),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
        Err(e) => panic!("clear memo: {e}"),
    }
}

// Verify one page is a prefix of the remaining ordered inventories. The
// benchmark cases have no individually oversized rows at the default budget.
fn validate_page(actual: &Value, expected: &Value, seen: &mut [usize; 3], wire: usize) -> Option<String> {
    const KINDS: [&str; 3] = ["changes", "workspaces", "git_worktrees"];
    assert!(wire <= 524288, "candidate wire {wire} exceeds default");
    assert_eq!(actual["current"], expected["current"]);
    let metadata = actual.get("pagination");
    let mut count = 0;
    for (i, kind) in KINDS.into_iter().enumerate() {
        let full = expected[kind].as_array().unwrap();
        let page = actual[kind].as_array().unwrap();
        assert_eq!(page.as_slice(), &full[seen[i]..seen[i] + page.len()], "{kind}");
        seen[i] += page.len();
        count += page.len();
        if let Some(meta) = metadata {
            assert_eq!(meta["total"][kind], full.len());
            assert_eq!(meta["returned"][kind], page.len());
            assert_eq!(meta["max_bytes"], 524288);
        }
    }
    let remaining = KINDS.iter().enumerate().any(|(i, k)| seen[i] < expected[*k].as_array().unwrap().len());
    let next = metadata.and_then(|m| m["next_cursor"].as_str()).map(str::to_string);
    assert_eq!(next.is_some(), remaining);
    if remaining {
        assert!(count > 0);
    }
    if metadata.is_none() {
        assert_eq!(actual, expected);
    }
    next
}

fn verify_traversal(bin: &Path, f: &Fixture, expected: &Value, c: Case) -> Value {
    let mut s = Server::new(bin, f);
    let mut args = json!({});
    let mut seen = [0; 3];
    let mut pages = 0;
    let mut total_bytes = 0;
    let mut max_bytes = 0;
    let mut latency = 0.0;
    loop {
        let (line, ms) = s.call("zit_status", args);
        pages += 1;
        total_bytes += line.len();
        max_bytes = max_bytes.max(line.len());
        latency += ms;
        let response = s.parse(&line);
        let (_, actual) = payload(&response);
        let next = validate_page(&actual, expected, &mut seen, line.len());
        if let Some(token) = next {
            assert!(pages <= c.changes + c.spaces + expected["git_worktrees"].as_array().unwrap().len() + 1);
            args = json!({"cursor":token});
        } else {
            break;
        }
    }
    s.ping();
    json!({"case":c.name,"pages":pages,"wire_total_bytes":total_bytes,"max_page_bytes":max_bytes,"sum_latency_ms":latency,
        "changes":seen[0],"workspaces":seen[1],"git_worktrees":seen[2]})
}

fn validate_first(arm: &str, actual: &Value, expected: &Value, wire: usize) {
    if arm == "candidate" {
        validate_page(actual, expected, &mut [0; 3], wire);
    } else {
        assert_eq!(actual, expected);
    }
}

fn sample(bin: &Path, f: &Fixture, expected: &Value, c: Case, arm: &str, cache: &str, rep: usize) -> Value {
    clear_memo(f);
    if cache == "warm" {
        let mut prime = Server::new(bin, f);
        let (line, _) = prime.call("zit_status", json!({}));
        let reply = prime.parse(&line);
        validate_first(arm, &payload(&reply).1, expected, line.len());
    }
    let mut s = Server::new(bin, f);
    let rss_before = s.mem("VmRSS:");
    let hwm_before = s.mem("VmHWM:");
    let (line, ms) = s.call("zit_status", json!({}));
    let hwm = s.mem("VmHWM:");
    let rss = s.mem("VmRSS:");
    let response = s.parse(&line);
    let (inner, actual) = payload(&response);
    validate_first(arm, &actual, expected, line.len());
    s.ping();
    json!({"case":c.name,"changes":c.changes,"reasons_target":c.reasons,
        "workspaces":c.spaces,"summary_target":c.summary,"arm":arm,"cache":cache,"rep":rep,
        "wire_bytes":line.len(),"inner_bytes":inner.len(),"latency_ms":ms,
        "rss_before_kib":rss_before,"rss_after_kib":rss,"hwm_before_kib":hwm_before,
        "peak_rss_kib":hwm,"has_more":actual["pagination"]["next_cursor"].is_string(),"over_1mib":line.len()>1048576,"over_512kib":line.len()>524288})
}

fn own_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_zit"))
}

#[test]
fn status_aggregate_regression() {
    let c = Case { name: "regression", changes: 8, reasons: 10, spaces: 2, summary: 128 };
    let f = build(c);
    let bin = own_bin();
    let versioned = cli(&bin, &f, &["status"]);
    let full = unversioned(versioned.clone());
    validate_fixture(&full, c);
    let mut s = Server::new(&bin, &f);
    let (line, _) = s.call("zit_status", json!({}));
    assert_eq!(payload(&s.parse(&line)).1, expected_brief(full.clone()));
    s.ping();
    verify_show(&bin, &f, &full);
    // CLI JSON must still include all reasons in every row.
    assert_eq!(cli(&bin, &f, &["status"]), versioned);
    let text = cmd(&bin, &f).arg("status").output().unwrap();
    assert!(text.status.success());
    let text = String::from_utf8(text.stdout).unwrap();
    assert!(text.contains("CHANGES (8)") && text.contains("WORKSPACES (2)"));
}

#[test]
#[ignore = "A/B benchmark; run with the provided local runner"]
fn status_scale_ab() {
    let baseline = PathBuf::from(env::var_os("ZIT_BASE_BIN").expect("ZIT_BASE_BIN"));
    let patch = PathBuf::from(env::var_os("ZIT_PR_BIN").expect("ZIT_PR_BIN"));
    let candidate = own_bin();
    let out = PathBuf::from(env::var_os("ZIT_BENCH_OUT").expect("ZIT_BENCH_OUT"));
    let mut log = fs::OpenOptions::new().create_new(true).write(true).open(out).unwrap();
    let mut traversal_log = fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(env::var_os("ZIT_TRAVERSAL_OUT").expect("ZIT_TRAVERSAL_OUT"))
        .unwrap();
    let cases = [
        Case { name: "empty", changes: 0, reasons: 0, spaces: 0, summary: 0 },
        Case { name: "rows100", changes: 100, reasons: 0, spaces: 0, summary: 0 },
        Case { name: "rows1000", changes: 1000, reasons: 0, spaces: 0, summary: 0 },
        Case { name: "conflicts100x10", changes: 100, reasons: 10, spaces: 0, summary: 0 },
        Case { name: "conflicts100x100", changes: 100, reasons: 100, spaces: 0, summary: 0 },
        Case { name: "conflicts1000x10", changes: 1000, reasons: 10, spaces: 0, summary: 0 },
        Case { name: "spaces100", changes: 0, reasons: 0, spaces: 100, summary: 0 },
        Case { name: "wide100", changes: 100, reasons: 10, spaces: 10, summary: 8192 },
        Case { name: "stress1000x100", changes: 1000, reasons: 100, spaces: 0, summary: 0 },
    ];
    let filter = env::var("ZIT_CASE").unwrap_or_else(|_| "conflicts100x10".into());
    let n = |key: &str, default: usize| env::var(key).ok().map(|s| s.parse().unwrap()).unwrap_or(default);
    let (cold, warm) = (n("ZIT_COLD", 5), n("ZIT_WARM", 20));
    assert!(cold > 0 && warm > 0);
    assert!(filter == "all" || cases.iter().any(|c| c.name == filter), "unknown case");
    for c in cases.into_iter().filter(|c| filter == "all" || c.name == filter) {
        eprintln!("fixture {}", c.name);
        let f = build(c);
        let versioned = cli(&baseline, &f, &["status"]);
        assert_eq!(cli(&patch, &f, &["status"]), versioned, "CLI JSON changed");
        assert_eq!(cli(&candidate, &f, &["status"]), versioned, "candidate CLI JSON changed");
        let full = unversioned(versioned);
        validate_fixture(&full, c);
        let brief = expected_brief(full.clone());
        verify_show(&baseline, &f, &full);
        verify_show(&patch, &f, &full);
        verify_show(&candidate, &f, &full);
        for (cache, count) in [("cold", cold), ("warm", warm)] {
            for rep in 0..count {
                let mut arms = [
                    ("base", baseline.as_path(), &full),
                    ("pr", patch.as_path(), &brief),
                    ("candidate", candidate.as_path(), &brief),
                ];
                arms.rotate_left(rep % 3);
                for (arm, bin, expected) in arms {
                    let v = sample(bin, &f, expected, c, arm, cache, rep);
                    writeln!(log, "{v}").unwrap();
                    log.flush().unwrap();
                    eprintln!("{} {cache} {arm} {rep}: {} bytes / {} ms", c.name, v["wire_bytes"], v["latency_ms"]);
                }
            }
        }
        let traversal = verify_traversal(&candidate, &f, &brief, c);
        writeln!(traversal_log, "{traversal}").unwrap();
        traversal_log.flush().unwrap();
        eprintln!("traversal {traversal}");
    }
}
