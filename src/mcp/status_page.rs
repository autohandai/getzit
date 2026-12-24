//! Byte-bounded MCP status pages. CLI and other tools keep their full results.
use crate::api;
use crate::git::Repo;
use crate::{Error, Result};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::io::{self, Write};
use std::path::Path;

pub(super) const DEFAULT_BYTES: usize = 512 * 1024;
pub(super) const MAX_BYTES: usize = 1024 * 1024;
const MIN_BYTES: usize = 4096;
const MAX_ID_BYTES: usize = 512;
const KINDS: [&str; 3] = ["changes", "workspaces", "git_worktrees"];

fn tool_reply(id: &Value, text: String, error: bool) -> Value {
    json!({"jsonrpc":"2.0","id":id,"result":{"content":[{"type":"text","text":text}],"isError":error}})
}

fn rpc_error(id: &Value, code: i32, message: &str) -> Value {
    json!({"jsonrpc":"2.0","id":id,"error":{"code":code,"message":message}})
}

// Count the bytes of pretty JSON when escaped as the outer MCP text string,
// including UTF-8, control characters, backslashes and quotes. No huge temporary
// string just to determine whether a status fits.
#[derive(Default)]
struct EscapedLen {
    bytes: usize,
    newlines: usize,
}
impl Write for EscapedLen {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        for &b in bytes {
            self.newlines += usize::from(b == b'\n');
            self.bytes += match b {
                b'"' | b'\\' | b'\n' | b'\r' | b'\t' | 8 | 12 => 2,
                0..=31 => 6,
                _ => 1,
            };
        }
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn escaped_len(value: &Value) -> Result<EscapedLen> {
    let mut count = EscapedLen::default();
    serde_json::to_writer_pretty(&mut count, value)?;
    Ok(count)
}

fn wire_len(id: &Value, value: &Value) -> Result<usize> {
    // Empty text contributes exactly the two JSON string quotes; add the
    // escaped text length and the line delimiter used in serve().
    Ok(serde_json::to_vec(&tool_reply(id, String::new(), false))?.len() + 1 + escaped_len(value)?.bytes)
}

struct HashWriter(Sha256);
impl Write for HashWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.update(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn fingerprint(value: &Value) -> Result<String> {
    let mut writer = HashWriter(Sha256::new());
    serde_json::to_writer(&mut writer, value)?;
    Ok(format!("{:x}", writer.0.finalize()))
}

fn cursor(snapshot: &str, offset: usize) -> String {
    format!("v1:{snapshot}:{offset}")
}

fn parse_cursor(token: &str) -> Result<(&str, usize)> {
    let bad = || Error::msg("invalid zit_status cursor; restart without cursor");
    if token.len() > 90 {
        return Err(bad());
    }
    let (digest, offset) = token.strip_prefix("v1:").and_then(|s| s.split_once(':')).ok_or_else(bad)?;
    if digest.len() != 64 || !digest.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)) {
        return Err(bad());
    }
    let offset: usize = offset.parse().map_err(|_| bad())?;
    if offset == 0 {
        return Err(bad());
    }
    Ok((digest, offset))
}

fn budget(args: &Value) -> Result<usize> {
    if !args.is_null() && !args.is_object() {
        return Err(Error::msg("zit_status arguments must be an object"));
    }
    match args.get("max_bytes") {
        None => Ok(DEFAULT_BYTES),
        Some(value) => value
            .as_u64()
            .filter(|n| (MIN_BYTES as u64..=MAX_BYTES as u64).contains(n))
            .map(|n| n as usize)
            .ok_or_else(|| Error::msg("max_bytes must be an integer between 4096 and 1048576")),
    }
}

/// Keep the PR #1 reason limit, regardless of whether pagination is needed.
fn brief(overview: &mut Value) {
    for row in overview["changes"].as_array_mut().into_iter().flatten() {
        let mut omitted = 0;
        for list in ["/detail", "/merge/reasons"] {
            if let Some(items) = row.pointer_mut(list).and_then(Value::as_array_mut) {
                omitted = omitted.max(items.len().saturating_sub(crate::view::MAX_REASONS));
                items.truncate(crate::view::MAX_REASONS);
            }
        }
        if omitted > 0 {
            row["omitted"] = json!(omitted);
        }
    }
}

// Limit pathological identities as well as ordinary metadata. The ordinal
// refers to the original ordered inventory, and the digest distinguishes
// non-UTF8 paths whose display prefixes collide.
fn preview(row: &Value, kind: &str, index: usize) -> Result<Value> {
    let key = if kind == "git_worktrees" { "path" } else { "id" };
    let identity = row[key].as_str().unwrap_or_default();
    let mut end = identity.len().min(128);
    while !identity.is_char_boundary(end) {
        end -= 1;
    }
    let field = if end == identity.len() {
        key
    } else if key == "path" {
        "path_prefix"
    } else {
        "id_prefix"
    };
    let detail_via = if kind == "changes" || kind == "current" { "zit_show" } else { "zit status --json" };
    let mut compact =
        json!({"truncated":true,"detail_via":detail_via,"row_index":index,"row_sha256":fingerprint(row)?});
    compact[field] = json!(&identity[..end]);
    if kind == "changes" {
        // Derived status and reason labels are bounded enums.
        compact["status"] = row["status"].clone();
        if row["reason"].is_string() {
            compact["reason"] = row["reason"].clone();
        }
    }
    Ok(compact)
}

// The delta for a pretty-printed row inside a top-level named array. The
// row starts four spaces in, including every subsequent pretty-print line.
// First element replaces [] with [ LF row LF two-spaces ]; following
// elements add comma + LF. LF is two escaped bytes in the outer JSON.
fn row_delta(row: &Value, first: bool) -> Result<usize> {
    let size = escaped_len(row)?;
    Ok(size.bytes + 4 * (size.newlines + 1) + if first { 6 } else { 3 })
}

fn lengths(value: &Value) -> [usize; 3] {
    KINDS.map(|kind| value[kind].as_array().map_or(0, Vec::len))
}

fn counts(sizes: [usize; 3]) -> Value {
    json!({"changes":sizes[0],"workspaces":sizes[1],"git_worktrees":sizes[2]})
}

fn paginate(mut full: Value, args: &Value, id: &Value, limit: usize) -> Result<Value> {
    let requested = match args.get("cursor") {
        None => None,
        Some(value) => Some(parse_cursor(value.as_str().ok_or_else(|| Error::msg("cursor must be a string"))?)?),
    };
    // Hash the complete snapshot, not just its shortened reasons: a change
    // hidden by brief() still invalidates a continuation. Stream the hash.
    let snapshot = fingerprint(&full)?;
    brief(&mut full);
    if requested.is_none() && wire_len(id, &full)? <= limit {
        return Ok(full);
    }
    let sizes = lengths(&full);
    let total: usize = sizes.iter().sum();
    let offset = match requested {
        Some((digest, _)) if digest != snapshot => {
            return Err(Error::msg("zit_status snapshot changed; restart without cursor"))
        }
        Some((_, offset)) if offset >= total => {
            return Err(Error::msg("invalid zit_status cursor offset; restart without cursor"))
        }
        Some((_, offset)) => offset,
        None => 0,
    };

    // Reserve the largest possible cursor and maximum returned counts. The
    // actual counts and cursor can only make the eventual response smaller.
    let mut page = json!({"current":std::mem::take(&mut full["current"]),"changes":[],"workspaces":[],"git_worktrees":[],
        "pagination":{"total":counts(sizes),"returned":counts(sizes),"next_cursor":cursor(&snapshot,usize::MAX),
            "truncated":true,"max_bytes":limit}});
    if wire_len(id, &page)? > limit / 2 {
        page["current"] = preview(&page["current"], "current", 0)?;
    }
    let mut used = wire_len(id, &page)?;
    if used > limit {
        return Err(Error::msg("zit_status budget too small for pagination metadata"));
    }
    let mut returned = [0; 3];
    let mut next = offset;
    let mut ordinal = 0;
    'kinds: for (kind_index, kind) in KINDS.into_iter().enumerate() {
        for (index, row) in full[kind].as_array().into_iter().flatten().enumerate() {
            ordinal += 1;
            if ordinal <= offset {
                continue;
            }
            let delta = row_delta(row, returned[kind_index] == 0)?;
            let (entry, delta) = if delta <= limit - used {
                (row.clone(), delta)
            } else if next != offset {
                // Let the next page try the intact row before shortening it.
                break 'kinds;
            } else {
                let compact = preview(row, kind, index)?;
                let delta = row_delta(&compact, true)?;
                if delta > limit - used {
                    return Err(Error::msg("zit_status budget too small for a row preview"));
                }
                (compact, delta)
            };
            page[kind].as_array_mut().expect("page array").push(entry);
            used += delta;
            returned[kind_index] += 1;
            next += 1;
        }
    }
    page["pagination"]["returned"] = counts(returned);
    page["pagination"]["next_cursor"] = if next < total { json!(cursor(&snapshot, next)) } else { Value::Null };
    // The counter is an optimisation. The final exact count is authoritative.
    if wire_len(id, &page)? > limit {
        return Err(Error::msg("zit_status page exceeded its response budget"));
    }
    Ok(page)
}

fn result(cwd: &Path, args: &Value, id: &Value, limit: usize) -> Result<Value> {
    // Invalid continuation syntax should not trigger expensive inspection.
    if let Some(token) = args.get("cursor") {
        parse_cursor(token.as_str().ok_or_else(|| Error::msg("cursor must be a string"))?)?;
    }
    let repo = Repo::discover(cwd)?;
    let full = serde_json::to_value(api::overview(&repo)?)?;
    paginate(full, args, id, limit)
}

pub(super) fn respond(cwd: &Path, args: &Value, id: &Value) -> Result<Value> {
    // A caller can itself supply an ID too large to echo within a bounded
    // response. Reject it with null ID rather than violating the budget.
    if serde_json::to_vec(id)?.len() > MAX_ID_BYTES {
        return Ok(rpc_error(&Value::Null, -32600, "zit_status request id exceeds 512 encoded bytes"));
    }
    let limit = budget(args);
    let cap = limit.as_ref().copied().unwrap_or(DEFAULT_BYTES);
    let reply = match limit.and_then(|limit| result(cwd, args, id, limit)) {
        Ok(value) => tool_reply(id, serde_json::to_string_pretty(&value)?, false),
        Err(err) => tool_reply(id, err.to_string(), true),
    };
    if serde_json::to_vec(&reply)?.len() < cap {
        Ok(reply)
    } else {
        Ok(tool_reply(id, "zit_status failed; response exceeded its byte budget".into(), true))
    }
}

/// Status pages must be standalone. Reject a batch containing a status
/// request before running any of its members: other tools (notably zit_show)
/// are intentionally unbounded, and a batch is one wire frame.
pub(super) fn reject_batch(batch: &[Value]) -> Result<Option<Value>> {
    if !batch
        .iter()
        .any(|msg| msg["method"] == "tools/call" && msg["params"]["name"] == "zit_status" && msg.get("id").is_some())
    {
        return Ok(None);
    }
    let message = "send zit_status as a standalone request, not in a JSON-RPC batch; no batch member ran";
    let mut size = 3; // brackets + LF
    let mut replies = Vec::new();
    for msg in batch {
        if let Some(id) = msg.get("id") {
            let reply = rpc_error(id, -32600, message);
            size += serde_json::to_vec(&reply)?.len() + usize::from(!replies.is_empty());
            if size > DEFAULT_BYTES {
                // A huge set of IDs cannot be echoed in a bounded frame.
                return Ok(Some(rpc_error(&Value::Null, -32600, message)));
            }
            replies.push(reply);
        }
    }
    Ok(Some(Value::Array(replies)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Value {
        json!({"current":{"id":"current"},"changes":[],"workspaces":[],"git_worktrees":[]})
    }

    fn actual_len(id: &Value, value: &Value) -> usize {
        serde_json::to_vec(&tool_reply(id, serde_json::to_string_pretty(value).unwrap(), false)).unwrap().len() + 1
    }

    #[test]
    fn counter_matches_wire_with_unicode_and_escaping() {
        let id = json!("id\n\"🦀");
        let values = json!([null, true, 42, "hello\n\t\u{0000}\u{0008}\u{000c}\\\"🦀", {"x":[1,2]}]);
        for value in values.as_array().unwrap() {
            assert_eq!(wire_len(&id, value).unwrap(), actual_len(&id, value));
        }
        let mut page = sample();
        let initial = wire_len(&id, &page).unwrap();
        let mut predicted = initial;
        for (i, row) in values.as_array().unwrap().iter().enumerate() {
            predicted += row_delta(row, i == 0).unwrap();
            page["changes"].as_array_mut().unwrap().push(row.clone());
            assert_eq!(predicted, actual_len(&id, &page));
        }
    }

    #[test]
    fn exact_boundary_is_unpaged_and_one_byte_less_is_bounded() {
        let mut full = sample();
        full["changes"] = json!([{"id":"a","summary":"🦀\n\"".repeat(1500)}]);
        let id = json!(123);
        let exact = wire_len(&id, &full).unwrap();
        assert!(exact > MIN_BYTES);
        let page = paginate(full.clone(), &json!({}), &id, exact).unwrap();
        assert_eq!(page, full);
        assert_eq!(actual_len(&id, &page), exact);
        let page = paginate(full, &json!({}), &id, exact - 1).unwrap();
        assert!(actual_len(&id, &page) < exact);
        assert_eq!(page["changes"][0]["id"], "a");
        assert!(page["pagination"]["next_cursor"].is_null());
        assert_eq!(page["changes"][0]["truncated"], true);
    }

    #[test]
    fn giant_current_and_each_giant_inventory_row_are_marked() {
        let mut full = sample();
        full["current"]["summary"] = json!("x".repeat(6000));
        full["changes"] = json!([{"id":"change","summary":"y".repeat(6000)}]);
        full["workspaces"] = json!([{"id":"ws","overlaps":["z".repeat(6000)]}]);
        full["git_worktrees"] = json!([{"path":"/🦀".repeat(1000),"task":"q".repeat(6000)}]);
        let id = json!("id");
        let mut args = json!({});
        let mut seen = [0; 3];
        for _ in 0..4 {
            let page = paginate(full.clone(), &args, &id, MIN_BYTES).unwrap();
            assert!(actual_len(&id, &page) <= MIN_BYTES);
            assert_eq!(page["current"]["id"], "current");
            assert_eq!(page["current"]["truncated"], true);
            for (i, kind) in KINDS.into_iter().enumerate() {
                for row in page[kind].as_array().unwrap() {
                    assert_eq!(row["truncated"], true);
                    assert_eq!(row["row_index"], 0);
                    assert_eq!(row["row_sha256"].as_str().unwrap().len(), 64);
                    seen[i] += 1;
                }
            }
            let next = &page["pagination"]["next_cursor"];
            if next.is_null() {
                break;
            }
            args["cursor"] = next.clone();
        }
        assert_eq!(seen, [1, 1, 1]);
    }

    #[test]
    fn omitted_reasons_still_change_snapshot() {
        let mut full = sample();
        full["changes"] = json!([{"id":"a","detail":[1,2,3,4],"summary":"a".repeat(3000)},
            {"id":"b","summary":"b".repeat(3000)}]);
        let id = json!(1);
        let page = paginate(full.clone(), &json!({}), &id, MIN_BYTES).unwrap();
        let token = page["pagination"]["next_cursor"].clone();
        assert!(token.is_string());
        full["changes"][0]["detail"][3] = json!(5);
        assert!(paginate(full, &json!({"cursor":token}), &id, MIN_BYTES)
            .unwrap_err()
            .to_string()
            .contains("snapshot changed"));
    }

    #[test]
    fn batch_rejection_is_bounded_and_preserves_normal_ids() {
        let status = json!({"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"zit_status"}});
        let ping = json!({"jsonrpc":"2.0","id":"next","method":"ping"});
        let notification = json!({"jsonrpc":"2.0","method":"ping"});
        let reply = reject_batch(&[status.clone(), ping.clone(), notification]).unwrap().unwrap();
        assert_eq!(reply.as_array().unwrap().len(), 2);
        assert_eq!(reply[0]["id"], 7);
        assert_eq!(reply[1]["id"], "next");
        assert_eq!(reply[0]["error"]["code"], -32600);
        assert!(reject_batch(&[ping]).unwrap().is_none());
        let mut oversized = status;
        oversized["id"] = json!("x".repeat(DEFAULT_BYTES));
        let reply = reject_batch(&[oversized]).unwrap().unwrap();
        assert_eq!(reply["id"], Value::Null);
        assert!(serde_json::to_vec(&reply).unwrap().len() < DEFAULT_BYTES);
    }
}
