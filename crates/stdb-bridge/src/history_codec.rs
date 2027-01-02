use crate::stdb_client::HistoryChunk;
use flate2::read::GzDecoder;
use serde_json::Value;
use std::collections::BTreeMap;
use std::io::Read;

pub fn parse_chunk_filename(filename: &str) -> Option<(u64, u64)> {
    let stem = filename.strip_suffix(".jsonl.gz")?;
    let (first_s, last_s) = stem.split_once('-')?;
    if first_s.is_empty()
        || first_s.len() > 20
        || last_s.is_empty()
        || last_s.len() > 20
        || !first_s.bytes().all(|b| b.is_ascii_digit())
        || !last_s.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let first: u64 = first_s.parse().ok()?;
    let last: u64 = last_s.parse().ok()?;
    if first > last {
        return None;
    }
    Some((first, last))
}

pub fn format_chunk_filename(first: u64, last: u64) -> String {
    format!("{first:020}-{last:020}.jsonl.gz")
}

pub fn decode_records(
    chunks: Vec<HistoryChunk>,
    after: u64,
    limit: usize,
) -> Result<(Vec<Value>, bool), String> {
    let mut sorted = chunks;
    sorted.sort_by(|a, b| {
        (a.first_seq, a.last_seq, &a.chunk_key).cmp(&(b.first_seq, b.last_seq, &b.chunk_key))
    });

    let mut found: BTreeMap<u64, Value> = BTreeMap::new();
    for chunk in sorted {
        let mut decoder = GzDecoder::new(chunk.gzip_bytes.as_slice());
        let mut text = String::new();
        decoder
            .read_to_string(&mut text)
            .map_err(|e| format!("failed to gunzip chunk {}: {e}", chunk.chunk_key))?;
        for line in text.lines() {
            if line.trim().is_empty() {
                continue;
            }
            let record: Value = serde_json::from_str(line)
                .map_err(|e| format!("invalid JSONL record in {}: {e}", chunk.chunk_key))?;
            if let Some(seq) = record.get("sequence").and_then(Value::as_u64) {
                found.entry(seq).or_insert(record);
            }
        }
    }

    let safe_limit = limit.clamp(1, 10_000);
    let mut matched: Vec<Value> = found
        .into_iter()
        .filter(|(seq, _)| *seq > after)
        .map(|(_, rec)| rec)
        .collect();
    let more = matched.len() > safe_limit;
    matched.truncate(safe_limit);
    Ok((matched, more))
}
