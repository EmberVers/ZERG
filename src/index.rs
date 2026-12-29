use crate::Context;
use anyhow::Result;
use rusqlite::{Connection, params};
use serde_json::{Value, json};
use std::time::Duration;

const BLOCK: usize = 3072;
const OVERLAP: usize = 512;
const EXCERPT: usize = 720;
const CUT: &str = "[…]";
const RESULT_BYTES: usize = 10_000;

pub fn add(ctx: &Context, label: &str, text: &str) -> Result<i64> {
    append(&mut open(ctx)?, &ctx.session, label, text)
}

pub fn add_batch(ctx: &Context, entries: &[(String, String)]) -> Result<Vec<i64>> {
    let mut db = open(ctx)?;
    let tx = db.transaction()?;
    let mut sources = Vec::with_capacity(entries.len());
    for (label, text) in entries {
        sources.push(insert_source(&tx, &ctx.session, label, text)?);
    }
    tx.commit()?;
    Ok(sources)
}

pub fn search(ctx: &Context, query: &str, source: Option<i64>, limit: usize) -> Result<Value> {
    lookup(&open(ctx)?, &ctx.session, query, source, limit)
}

pub fn counts(ctx: &Context) -> Result<(i64, i64)> {
    totals(&open(ctx)?, &ctx.session)
}

fn open(ctx: &Context) -> Result<Connection> {
    initialize(Connection::open(ctx.data.join("content.sqlite"))?)
}

fn initialize(db: Connection) -> Result<Connection> {
    db.busy_timeout(Duration::from_secs(5))?;
    db.execute_batch(
        "PRAGMA foreign_keys = ON;
         CREATE TABLE IF NOT EXISTS sources(
             id INTEGER PRIMARY KEY, session TEXT NOT NULL, label TEXT NOT NULL
         );
         CREATE INDEX IF NOT EXISTS sources_session ON sources(session);
         CREATE TABLE IF NOT EXISTS chunks(
             id INTEGER PRIMARY KEY, source INTEGER NOT NULL REFERENCES sources(id),
             line_start INTEGER NOT NULL, line_end INTEGER NOT NULL, body TEXT NOT NULL
         );
         CREATE INDEX IF NOT EXISTS chunks_source ON chunks(source);
         CREATE VIRTUAL TABLE IF NOT EXISTS chunk_fts USING fts5(
             body, content='chunks', content_rowid='id', tokenize='trigram'
         );",
    )?;
    Ok(db)
}

fn append(db: &mut Connection, session: &str, label: &str, text: &str) -> Result<i64> {
    let tx = db.transaction()?;
    let source = insert_source(&tx, session, label, text)?;
    tx.commit()?;
    Ok(source)
}

fn insert_source(
    tx: &rusqlite::Transaction<'_>,
    session: &str,
    label: &str,
    text: &str,
) -> Result<i64> {
    tx.execute(
        "INSERT INTO sources(session,label) VALUES(?1,?2)",
        [session, label],
    )?;
    let source = tx.last_insert_rowid();
    {
        let mut put =
            tx.prepare("INSERT INTO chunks(source,line_start,line_end,body) VALUES(?1,?2,?3,?4)")?;
        let mut index = tx.prepare("INSERT INTO chunk_fts(rowid,body) VALUES(?1,?2)")?;
        let mut rest = text;
        let mut line = 1usize;
        loop {
            let mut end = rest.floor_char_boundary(BLOCK);
            if end < rest.len()
                && let Some(last) = rest[..end].rfind('\n')
            {
                end = last + 1;
            }
            let body = &rest[..end];
            let breaks = body.matches('\n').count();
            let last_line = line + breaks - usize::from(body.ends_with('\n'));
            put.execute(params![source, line, last_line, body])?;
            index.execute(params![tx.last_insert_rowid(), body])?;
            if end == rest.len() {
                break;
            }
            // Only split inside a line when it cannot fit. Preserve words across that cut.
            if breaks == 0 {
                end = rest.floor_char_boundary(end - OVERLAP);
            }
            rest = &rest[end..];
            line += breaks;
        }
    }
    Ok(source)
}

fn totals(db: &Connection, session: &str) -> Result<(i64, i64)> {
    Ok(db.query_row(
        "SELECT count(DISTINCT s.id), count(c.id) FROM sources s
         LEFT JOIN chunks c ON c.source=s.id WHERE s.session=?1",
        [session],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?)
}

fn lookup(
    db: &Connection,
    session: &str,
    query: &str,
    source: Option<i64>,
    limit: usize,
) -> Result<Value> {
    let query = query.trim();
    if limit == 0 || query.len() > BLOCK || (query.is_empty() && source.is_none()) {
        return Ok(json!([]));
    }
    let limit = if query.is_empty() { 1 } else { limit.min(12) };
    // Quoted trigram phrases keep punctuation literal. Short terms have no trigrams.
    let phrase;
    let (join, filter, needle, marked) = if query.chars().nth(2).is_some() && !query.contains('\0')
    {
        phrase = format!("\"{}\"", query.replace('"', "\"\""));
        (
            "JOIN chunk_fts ON chunk_fts.rowid=c.id",
            "chunk_fts MATCH ?3",
            phrase.as_str(),
            // Make the first inserted byte differ from the first matched byte.
            // Comparing prefixes then works even if the marker occurs in the log.
            if query.starts_with('[') {
                "highlight(chunk_fts,0,']','')"
            } else {
                "highlight(chunk_fts,0,'[','')"
            },
        )
    } else {
        ("", "instr(lower(c.body), lower(?3)) > 0", query, "''")
    };
    let sql = format!(
        "SELECT s.id,s.label,c.line_start,c.body,
                {marked},
                EXISTS(SELECT 1 FROM chunks p WHERE p.id=c.id-1 AND p.source=c.source AND p.line_end=c.line_start),
                EXISTS(SELECT 1 FROM chunks n WHERE n.id=c.id+1 AND n.source=c.source AND n.line_start=c.line_end)
         FROM sources s JOIN chunks c ON c.source=s.id {join}
         WHERE s.session=?1 AND (?2 IS NULL OR s.id=?2) AND {filter}
         ORDER BY s.id DESC,c.id LIMIT ?4"
    );
    let mut stmt = db.prepare(&sql)?;
    let mut rows = stmt.query(params![session, source, needle, limit])?;
    let mut hits = Vec::new();
    let mut bytes = 2; // JSON array brackets
    let mut previous = None;
    let chars = query.chars().count();
    let breaks = query.matches('\n').count() as i64;
    'rows: while let Some(row) = rows.next()? {
        let source: i64 = row.get(0)?;
        let label = row.get_ref(1)?.as_str()?;
        let mut line: i64 = row.get(2)?;
        let body = row.get_ref(3)?.as_str()?;
        let marked = row.get_ref(4)?.as_str()?;
        let mut last = 0;
        for hit in offsets(body, marked, query) {
            line += body[last..hit].matches('\n').count() as i64;
            last = hit;
            // A block can contain many matching lines. Repeated terms on the
            // same line and the 512-byte overlap must not spend the quota twice.
            if previous == Some((source, line)) {
                continue;
            }
            previous = Some((source, line));
            let (end, text) = if query.is_empty() {
                let clipped = body.len() > EXCERPT || row.get::<_, bool>(6)?;
                let suffix = if clipped { CUT } else { "" };
                let preview = &body[..body.floor_char_boundary(EXCERPT - suffix.len())];
                let end = line + preview.matches('\n').count() as i64
                    - i64::from(preview.ends_with('\n'));
                (end, format!("{preview}{suffix}"))
            } else {
                (
                    line + breaks,
                    excerpt(body, hit, chars, row.get(5)?, row.get(6)?),
                )
            };
            let hit = json!({
                "source": source,
                "label": &label[..label.floor_char_boundary(160)],
                "line_start": line,
                "line_end": end,
                "text": text,
            });
            bytes += serde_json::to_vec(&hit)?.len() + usize::from(!hits.is_empty());
            if bytes > RESULT_BYTES {
                break 'rows;
            }
            hits.push(hit);
            if hits.len() == limit {
                break 'rows;
            }
        }
    }
    if hits.is_empty() && query.contains(' ') {
        return related_lines(db, session, source, query, limit);
    }
    Ok(Value::Array(hits))
}

// Fall back only for plain terms. Paths, quoted phrases, punctuation, short
// tokens and multiline evidence keep literal semantics. A chunk-level AND
// is a candidate, never proof that the terms describe the same log entry.
fn related_lines(
    db: &Connection,
    session: &str,
    source: Option<i64>,
    query: &str,
    limit: usize,
) -> Result<Value> {
    let mut terms: Vec<_> = query
        .split(' ')
        .filter(|s| !s.is_empty())
        .take(7)
        .map(str::to_ascii_lowercase)
        .collect();
    if !(2..=6).contains(&terms.len())
        || terms.iter().any(|term| {
            term.chars().count() < 3 || !term.chars().all(|c| c.is_alphanumeric() || c == '_')
        })
    {
        return Ok(json!([]));
    }
    terms.sort_unstable();
    terms.dedup();
    if terms.len() < 2 {
        return Ok(json!([]));
    }
    let phrase = terms
        .iter()
        .map(|s| format!("\"{s}\""))
        .collect::<Vec<_>>()
        .join(" AND ");
    let mut stmt = db.prepare(
        "SELECT c.source,s.label,c.line_start,c.body,
                EXISTS(SELECT 1 FROM chunks p WHERE p.id=c.id-1 AND p.source=c.source AND p.line_end=c.line_start),
                EXISTS(SELECT 1 FROM chunks n WHERE n.id=c.id+1 AND n.source=c.source AND n.line_start=c.line_end)
         FROM chunk_fts JOIN chunks c ON chunk_fts.rowid=c.id JOIN sources s ON c.source=s.id
         WHERE s.session=?1 AND (?2 IS NULL OR s.id=?2) AND chunk_fts MATCH ?3
         ORDER BY s.id DESC,c.id LIMIT 64"
    )?;
    let mut rows = stmt.query(params![session, source, phrase])?;
    let mut hits = Vec::new();
    let mut bytes = 2;
    let mut previous = None;
    'rows: while let Some(row) = rows.next()? {
        let id: i64 = row.get(0)?;
        let label = row.get_ref(1)?.as_str()?;
        let first: i64 = row.get(2)?;
        let body = row.get_ref(3)?.as_str()?;
        let mut lines = body.lines().enumerate().peekable();
        while let Some((i, line)) = lines.next() {
            let number = first + i as i64;
            if previous == Some((id, number)) {
                continue;
            }
            let lower = line.to_ascii_lowercase();
            let Some(at) = lower.find(&terms[0]) else {
                continue;
            };
            let text = excerpt(
                line,
                at,
                terms[0].chars().count(),
                i == 0 && row.get(4)?,
                lines.peek().is_none() && row.get(5)?,
            );
            let shown = text.to_ascii_lowercase();
            if !terms.iter().all(|t| shown.contains(t)) {
                continue;
            }
            previous = Some((id, number));
            let hit = json!({"source":id, "label":&label[..label.floor_char_boundary(160)],
                "line_start":number, "line_end":number, "text":text, "match":"all_terms"});
            bytes += serde_json::to_vec(&hit)?.len() + usize::from(!hits.is_empty());
            if bytes > RESULT_BYTES {
                break 'rows;
            }
            hits.push(hit);
            if hits.len() == limit {
                break 'rows;
            }
        }
    }
    Ok(Value::Array(hits))
}

fn offsets(body: &str, marked: &str, query: &str) -> Vec<usize> {
    if query.is_empty() {
        return vec![0];
    }
    if marked.is_empty() {
        // The short-term SQLite fallback folds ASCII only.
        return body
            .to_ascii_lowercase()
            .match_indices(&query.to_ascii_lowercase())
            .map(|(at, _)| at)
            .collect();
    }
    // SQLite inserted one distinct ASCII byte before each FTS match.
    // Align to the original bytes so Unicode case folding cannot shift positions.
    let mut hits = Vec::new();
    let mut original = 0;
    for byte in marked.bytes() {
        if body.as_bytes().get(original) == Some(&byte) {
            original += 1;
        } else if original < body.len() && body.is_char_boundary(original) {
            hits.push(original);
        }
    }
    hits
}

fn excerpt(body: &str, hit: usize, chars: usize, continued: bool, continues: bool) -> String {
    let after = body[hit..]
        .char_indices()
        .nth(chars)
        .map_or(body.len(), |(i, _)| hit + i);
    let left = body[..hit].rfind('\n').map_or(0, |i| i + 1);
    let right = body[after..].find('\n').map_or(body.len(), |i| after + i);
    let line = &body[left..right];
    let line = line.strip_suffix('\r').unwrap_or(line);
    let continued = continued && left == 0;
    let continues = continues && right == body.len();
    if !continued && !continues && line.len() <= EXCERPT {
        return line.to_owned();
    }
    let budget = EXCERPT - 2 * CUT.len();
    let before = budget.saturating_sub(after - hit) / 2;
    let start = line.ceil_char_boundary(
        (hit - left)
            .saturating_sub(before)
            .min(line.len().saturating_sub(budget)),
    );
    let end = line.floor_char_boundary(start + budget);
    let prefix = if start > 0 || continued { CUT } else { "" };
    let suffix = if end < line.len() || continues {
        CUT
    } else {
        ""
    };
    format!("{prefix}{}{suffix}", &line[start..end])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_isolation_and_literal_queries() -> Result<()> {
        let mut db = initialize(Connection::open_in_memory()?)?;
        let text = r#"查找工程目录 D:\项目\src\foo_bar.rs "x:y" A%"#;
        let one = append(&mut db, "a", "code", text)?;
        let two = append(&mut db, "b", "secret", text)?;
        assert_eq!(totals(&db, "a")?, (1, 1));
        assert_eq!(totals(&db, "other")?, (0, 0));
        for q in [
            "工程目录",
            "目录",
            "查",
            r"D:\项目\src",
            "FOO_bar",
            "\"x:y\"",
            "A%",
        ] {
            let hits = lookup(&db, "a", q, None, 20)?;
            assert_eq!(hits.as_array().unwrap().len(), 1, "{q}");
            assert_eq!(hits[0]["source"], one);
            assert_eq!(lookup(&db, "a", q, Some(two), 1)?, json!([]));
        }
        assert_eq!(lookup(&db, "a", "", Some(two), 1)?, json!([]));
        Ok(())
    }

    #[test]
    fn matched_lines_keep_original_case_and_evidence() -> Result<()> {
        let mut db = initialize(Connection::open_in_memory()?)?;
        let text = format!(
            "{}\r\n[ÉTÉ] 证据🦀\r\n第二行\r\n无关尾部",
            "[[]]".repeat(400)
        );
        let id = append(&mut db, "a", "log", &text)?;
        for query in ["[été]", "été", "证据"] {
            let hits = lookup(&db, "a", query, Some(id), 1)?;
            assert_eq!(hits[0]["text"], "[ÉTÉ] 证据🦀");
            assert_eq!(hits[0]["line_start"], 2);
            assert_eq!(hits[0]["line_end"], 2);
        }
        let hits = lookup(&db, "a", "🦀\r\n第二", Some(id), 1)?;
        assert_eq!(hits[0]["text"], "[ÉTÉ] 证据🦀\r\n第二行");
        assert_eq!(hits[0]["line_start"], 2);
        assert_eq!(hits[0]["line_end"], 3);
        Ok(())
    }

    #[test]
    fn many_matching_lines_share_one_chunk_with_one_result_per_line() -> Result<()> {
        let mut db = initialize(Connection::open_in_memory()?)?;
        let id = append(
            &mut db,
            "a",
            "log",
            "[[ÉTÉ] one [été] 错错\r\nnoise\n[été] two 错\n[ÉTÉ] three 错",
        )?;
        for query in ["[été]", "été", "错"] {
            let rows = lookup(&db, "a", query, Some(id), 6)?;
            let lines: Vec<_> = rows
                .as_array()
                .unwrap()
                .iter()
                .map(|r| r["line_start"].as_i64().unwrap())
                .collect();
            assert_eq!(lines, [1, 3, 4]);
            assert_eq!(
                lookup(&db, "a", query, Some(id), 2)?
                    .as_array()
                    .unwrap()
                    .len(),
                2
            );
        }
        Ok(())
    }

    #[test]
    fn related_terms_stay_on_the_same_visible_line_and_never_override_exact_hits() -> Result<()> {
        let mut db = initialize(Connection::open_in_memory()?)?;
        let id = append(
            &mut db,
            "a",
            "log",
            "ALPHA5021\nBETA9532\nBETA9532 field=42 ALPHA5021\n",
        )?;
        let pair = "ALPHA5021 BETA9532";
        let hits = lookup(&db, "a", pair, Some(id), 6)?;
        assert_eq!(hits.as_array().unwrap().len(), 1);
        assert_eq!(hits[0]["match"], "all_terms");
        assert_eq!(hits[0]["line_start"], 3);
        assert_eq!(hits[0]["text"], "BETA9532 field=42 ALPHA5021");
        assert_eq!(lookup(&db, "b", pair, Some(id), 6)?, json!([]));
        for q in [
            "ALPHA5021\n BETA9532",
            "\"ALPHA5021 BETA9532\"",
            "ALPHA5021 ALPHA5021",
            "ALPHA5021 42",
        ] {
            assert_eq!(lookup(&db, "a", q, Some(id), 6)?, json!([]));
        }
        let exact = append(&mut db, "a", "exact", pair)?;
        let rows = lookup(&db, "a", pair, None, 6)?;
        assert_eq!(rows.as_array().unwrap().len(), 1);
        assert_eq!(rows[0]["source"], exact);
        assert!(rows[0].get("match").is_none());
        Ok(())
    }

    #[test]
    fn full_query_fits_between_utf8_cut_markers() -> Result<()> {
        let mut db = initialize(Connection::open_in_memory()?)?;
        let query = "🦀".repeat(128);
        let text = format!(
            "前缀{}{}凭据{}终点",
            "字".repeat(351),
            query,
            "🍎".repeat(300)
        );
        let id = append(&mut db, "a", "log", &text)?;
        let hits = lookup(&db, "a", &query, Some(id), 1)?;
        let snippet = hits[0]["text"].as_str().unwrap();
        assert!(snippet.len() <= EXCERPT && snippet.contains(&format!("{query}凭据")));
        assert!(snippet.starts_with("[…]") && snippet.ends_with("[…]"));
        for term in ["前缀", "终点"] {
            let hits = lookup(&db, "a", term, Some(id), 1)?;
            assert!(hits[0]["text"].as_str().unwrap().contains(term));
        }
        Ok(())
    }

    #[test]
    fn long_line_keeps_utf8_line_numbers_and_preview() -> Result<()> {
        let mut db = initialize(Connection::open_in_memory()?)?;
        let text = format!(
            "first\r\n{}\nlast",
            "🦀".repeat(BLOCK / 4 - 1) + "cross_boundary" + &"字".repeat(BLOCK)
        );
        let source = append(&mut db, "a", "long", &text)?;
        assert!(totals(&db, "a")?.1 > 3);
        assert_eq!(lookup(&db, "a", " ", None, 12)?, json!([]));
        let preview = lookup(&db, "a", "", Some(source), 12)?;
        assert_eq!(preview.as_array().unwrap().len(), 1);
        assert_eq!(preview[0]["text"], "first\r\n");
        let hits = lookup(&db, "a", "CROSS_boundary", Some(source), 1)?;
        assert_eq!(hits[0]["line_start"], 2);
        assert_eq!(hits[0]["line_end"], 2);
        let snippet = hits[0]["text"].as_str().unwrap();
        assert!(snippet.contains("cross_boundary") && snippet.len() <= EXCERPT);
        assert_eq!(lookup(&db, "a", "last", None, 1)?[0]["line_end"], 3);
        Ok(())
    }

    #[test]
    fn appended_sources_and_escaped_json_are_bounded() -> Result<()> {
        let mut db = initialize(Connection::open_in_memory()?)?;
        for _ in 0..15 {
            append(&mut db, "a", "same", "needle")?;
        }
        assert_eq!(totals(&db, "a")?, (15, 15));
        assert_eq!(
            lookup(&db, "a", "needle", None, 30)?
                .as_array()
                .unwrap()
                .len(),
            12
        );
        for _ in 0..12 {
            append(
                &mut db,
                "a",
                &"🔎".repeat(100),
                &("match".to_owned() + &"\u{1}".repeat(800)),
            )?;
        }
        let hits = lookup(&db, "a", "match", None, 12)?;
        assert!(!hits.as_array().unwrap().is_empty());
        assert!(serde_json::to_vec(&hits)?.len() <= RESULT_BYTES);
        Ok(())
    }
}
