use crate::execute::{self, DEFAULT_MS, LANGUAGES, MAX_MS, MIN_MS, REPLY_BYTES as LIMIT};
use anyhow::{Context as _, Result, ensure};
use serde::Deserialize;
use serde_json::{Value, json};
use std::time::{Duration, Instant};

const MAX_ITEMS: usize = 6;

pub fn register(list: &mut Vec<Value>) {
    if !execute::enabled() {
        return;
    }
    list.push(crate::tool(
        "zerg_batch",
        "1-6 authorized unsandboxed calls in order. Stop on failure. 120s total. No secrets.",
        json!({
            "items": {
                "type": "array", "minItems": 1, "maxItems": MAX_ITEMS,
                "items": crate::input_schema(execute::properties(), execute::REQUIRED)
            }
        }),
        &["items"],
    ));
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Batch {
    items: Vec<Value>,
}

// Check the entire request before any side effects. Project files are resolved
// by zerg_execute at use time, since an earlier item may create or change one.
fn validate(ctx: &crate::Context, item: &Value) -> Result<()> {
    let fields = item.as_object().context("expected an object")?;
    for (key, value) in fields {
        let valid = match key.as_str() {
            "language" => value.as_str().is_some_and(|s| LANGUAGES.contains(&s)),
            "code" => value
                .as_str()
                .is_some_and(|s| execute::validate_code(s).is_ok()),
            "path" => value
                .as_str()
                .is_some_and(|s| !s.is_empty() && !s.contains('\0')),
            "query" => value
                .as_str()
                .is_some_and(|s| s.len() <= execute::MAX_QUERY_BYTES),
            "timeout_ms" => value
                .as_u64()
                .is_some_and(|n| (MIN_MS..=MAX_MS).contains(&n)),
            _ => false,
        };
        ensure!(valid, "invalid or unexpected item field");
    }
    ensure!(
        execute::REQUIRED
            .iter()
            .all(|key| fields.contains_key(*key)),
        "language and code required"
    );
    if let Some(path) = item["path"].as_str() {
        crate::context::checked_candidate(ctx, path.as_ref(), true)?;
    }
    Ok(())
}

pub fn call(ctx: &crate::Context, args: Value) -> Result<Value> {
    ensure!(execute::enabled(), "execution not enabled for this process");
    run(ctx, args, |item, budget| {
        let mut out = crate::dispatch(ctx, "zerg_execute", item)?;
        // An output that fits a single execute reply may not fit its batch share.
        // Index the full text once before clipping, never an existing preview.
        if out["source"].is_null()
            && out["truncated"] == false
            && serde_json::to_vec(&out)?.len() > budget
            && out["text"].as_str().is_some_and(|s| !s.is_empty())
        {
            let input = json!({"label":"batch output","text":out["text"]});
            match crate::dispatch(ctx, "zerg_index", input) {
                Ok(index) => out["source"] = index["source"].clone(),
                Err(_) => out["warning"] = json!("index failed; command already executed"),
            }
        }
        Ok(out)
    })
}

fn timeout_ms(item: &Value, elapsed: Duration) -> Option<u64> {
    let left = Duration::from_millis(MAX_MS).saturating_sub(elapsed);
    let remaining = left.as_millis() as u64;
    let requested = item["timeout_ms"].as_u64().unwrap_or(DEFAULT_MS);
    (remaining >= MIN_MS).then_some(requested.min(remaining))
}

fn run(
    ctx: &crate::Context,
    args: Value,
    mut execute: impl FnMut(Value, usize) -> Result<Value>,
) -> Result<Value> {
    let start = Instant::now();
    ensure!(args.is_object(), "batch arguments must be an object");
    let Batch { items } = serde_json::from_value(args)?;
    ensure!((1..=MAX_ITEMS).contains(&items.len()), "expected 1-6 items");
    for (i, item) in items.iter().enumerate() {
        validate(ctx, item).with_context(|| format!("invalid items[{i}]"))?;
    }

    let mut results = Vec::with_capacity(items.len());
    let mut stopped = false;
    // Reserve the envelope and all commas. Carry unused bytes forward.
    let mut available = LIMIT - 64;
    let count = items.len();
    for (i, mut item) in items.into_iter().enumerate() {
        let budget = available / (count - i);
        let out = if let Some(timeout) = timeout_ms(&item, start.elapsed()) {
            item["timeout_ms"] = json!(timeout);
            execute(item, budget).unwrap_or_else(|err| {
                json!({"exit_code":null,"timed_out":false,"source":null,
                       "error":true,"text":err.to_string()})
            })
        } else {
            json!({"exit_code":null,"timed_out":true,"source":null,
                   "text":"batch timeout budget exhausted before execution"})
        };
        stopped = out["exit_code"].as_i64() != Some(0)
            || out["timed_out"] != false
            || out.get("warning").is_some()
            || out.get("error").is_some();
        let row = compact(out, budget)?;
        available -= serde_json::to_vec(&row)?.len();
        results.push(row);
        if stopped {
            break;
        }
    }
    Ok(json!({"results":results,"stopped":stopped}))
}

fn compact(mut row: Value, budget: usize) -> Result<Value> {
    // Count JSON escaping as well as UTF-8. Prefer query hits to a generic preview.
    while serde_json::to_vec(&row)?.len() > budget {
        row["truncated"] = json!(true);
        if let Some(hits) = row.get_mut("matches").and_then(Value::as_array_mut)
            && hits.len() > 1
        {
            hits.pop();
            continue;
        }
        let text = row["text"].as_str().unwrap_or_default();
        if !text.is_empty() {
            row["text"] = json!(&text[..text.floor_char_boundary(text.len() / 2)]);
        } else if let Some(hit) = row["matches"].get(0) {
            row["text"] = hit["text"].clone();
            row.as_object_mut().unwrap().remove("matches");
        } else {
            return Ok(
                json!({"exit_code":row["exit_code"],"timed_out":row["timed_out"],
                             "source":row["source"],"text":"","truncated":true}),
            );
        }
    }
    Ok(row)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(args: Value, execute: impl FnMut(Value, usize) -> Result<Value>) -> Result<Value> {
        let ctx = crate::Context {
            root: env!("CARGO_MANIFEST_DIR").into(),
            project: "test".into(),
            session: "test".into(),
            host_access: false,
            data: Default::default(),
        };
        super::run(&ctx, args, execute)
    }

    fn item() -> Value {
        json!({"language":"python","code":"pass"})
    }

    #[test]
    fn deadline_caps_each_timeout_without_rounding_up() {
        let mut args = item();
        args["timeout_ms"] = json!(500);
        assert_eq!(timeout_ms(&args, Duration::ZERO), Some(500));
        let edge = Duration::from_millis(MAX_MS - MIN_MS);
        assert_eq!(timeout_ms(&args, edge), Some(MIN_MS));
        assert_eq!(timeout_ms(&args, edge + Duration::from_nanos(1)), None);
    }

    #[test]
    fn preflight_rejects_late_errors_without_running_anything() {
        for bad in [
            json!({"language":"python"}),
            json!({"language":"python","code":" "}),
            json!({"language":"python","code":"pass","tool":"zerg_batch"}),
            json!({"language":"python","code":"pass","path":null}),
            json!({"language":"python","code":"pass","query":"字".repeat(171)}),
            json!({"language":"python","code":"pass","timeout_ms":99}),
            json!({"language":"other","code":"pass"}),
        ] {
            assert!(run(json!({"items":[item(),bad]}), |_, _| panic!()).is_err());
        }
        for items in [vec![], vec![item(); 7]] {
            assert!(run(json!({"items":items}), |_, _| panic!()).is_err());
        }
    }

    #[test]
    fn stops_once_and_keeps_previous_results() -> Result<()> {
        for failure in [
            Ok(json!({"exit_code":1,"timed_out":false,"source":null,"text":"failed"})),
            Ok(json!({"exit_code":0,"timed_out":true,"source":null,"text":""})),
            Ok(json!({"exit_code":0,"timed_out":false,"source":1,"text":"","warning":"search"})),
            Err(anyhow::anyhow!("dispatch failed")),
        ] {
            let mut replies = [
                Ok(json!({"exit_code":0,"timed_out":false,"source":7,"text":"ok"})),
                failure,
            ]
            .into_iter();
            let out = run(json!({"items":vec![item(); 3]}), |_, _| {
                replies.next().unwrap()
            })?;
            assert_eq!(out["stopped"], true);
            assert_eq!(out["results"].as_array().unwrap().len(), 2);
            assert_eq!(out["results"][0]["source"], 7);
        }
        Ok(())
    }

    #[test]
    fn bounds_escaped_output_and_preserves_sources() -> Result<()> {
        let mut n = 0;
        let out = run(json!({"items":vec![item(); MAX_ITEMS]}), |args, _| {
            assert_eq!(args["timeout_ms"], 30_000);
            n += 1;
            Ok(json!({"exit_code":0,"timed_out":false,"source":n,
                      "text":"字\u{1}\n".repeat(900),
                      "matches":vec![json!({"text":"hit".repeat(200)}); 6]}))
        })?;
        assert_eq!(out["stopped"], false);
        assert_eq!(out["results"][5]["source"], 6);
        assert_eq!(out["results"][0]["matches"].as_array().unwrap().len(), 1);
        assert!(serde_json::to_vec(&out)?.len() <= LIMIT);
        Ok(())
    }
}
