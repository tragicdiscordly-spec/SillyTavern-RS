//! Synchronous wasm32 ABI. A caller owns each `st_alloc` buffer, initializes it
//! before use, and releases it once with its original length. Result buffers
//! are independent: release their opaque i64 handle once with `st_free_result`.
//! Zero is a failed call, not a successful empty JSON value.

use aho_corasick::AhoCorasick;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use regex::RegexBuilder;
use serde::{Deserialize, Serialize, de::IgnoredAny};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;

fn encode(value: &impl Serialize) -> Option<Vec<u8>> {
    serde_json::to_vec(value).ok()
}

#[derive(Deserialize)]
struct Scan {
    haystack: String,
    entries: Vec<Entry>,
}

#[derive(Deserialize)]
struct Entry {
    uid: Value,
    keys: Vec<String>,
    #[serde(default)]
    secondary_keys: Vec<String>,
    #[serde(default)]
    case_sensitive: bool,
    #[serde(default)]
    match_whole_words: bool,
    #[serde(default)]
    use_regex: bool,
    #[serde(default)]
    selective: bool,
    #[serde(default)]
    selective_logic: u8,
}

fn word(c: char) -> bool {
    c == '_' || c.is_alphanumeric()
}

fn whole(text: &str, start: usize, end: usize) -> bool {
    !text[..start].chars().next_back().is_some_and(word)
        && !text[end..].chars().next().is_some_and(word)
}

// Delimited regex keys supply their own flags and boundaries. Unsupported
// expressions decline the scan so the caller can use its JS matcher instead.
fn regex_hit(key: &str, text: &str) -> Option<bool> {
    let (pattern, flags) = key.strip_prefix('/')?.rsplit_once('/')?;
    let mut seen = 0u32;
    for flag in flags.bytes() {
        if !b"dgimsuy".contains(&flag) {
            return None;
        }
        let bit = 1 << (flag - b'a');
        if seen & bit != 0 {
            return None;
        }
        seen |= bit;
    }
    let re = RegexBuilder::new(pattern)
        .case_insensitive(flags.contains('i'))
        .multi_line(flags.contains('m'))
        .dot_matches_new_line(flags.contains('s'))
        .build()
        .ok()?;
    Some(if flags.contains('y') {
        re.find(text).is_some_and(|m| m.start() == 0)
    } else {
        re.is_match(text)
    })
}

fn scan_world_info(input: &[u8]) -> Option<Vec<u8>> {
    let Scan { haystack, entries } = serde_json::from_slice(input).ok()?;
    let mut groups = [Vec::new(), Vec::new()]; // original / lowercase
    let mut hits = Vec::new();
    for entry in &entries {
        let secondary = if entry.selective { entry.secondary_keys.as_slice() } else { &[] };
        for key in entry.keys.iter().chain(secondary) {
            let hit = if entry.use_regex && key.starts_with('/') {
                regex_hit(key, &haystack)?
            } else {
                if !key.is_empty() {
                    let fold = !entry.case_sensitive;
                    let literal = if fold { key.to_lowercase() } else { key.clone() };
                    groups[usize::from(fold)].push((literal, hits.len(), entry.match_whole_words));
                }
                false
            };
            hits.push(hit);
        }
    }
    for (fold, patterns) in groups.iter().enumerate() {
        if patterns.is_empty() {
            continue;
        }
        let folded;
        let text = if fold == 0 {
            haystack.as_str()
        } else {
            folded = haystack.to_lowercase();
            folded.as_str()
        };
        let ac = AhoCorasick::new(patterns.iter().map(|p| p.0.as_str())).ok()?;
        let mut pending = patterns.len();
        for m in ac.find_overlapping_iter(text) {
            let (_, slot, boundary) = &patterns[m.pattern().as_usize()];
            if !hits[*slot] && (!*boundary || whole(text, m.start(), m.end())) {
                hits[*slot] = true;
                pending -= 1;
                if pending == 0 {
                    break;
                }
            }
        }
    }
    let mut matched_uids = Vec::new();
    let mut rest = hits.as_slice();
    for entry in entries {
        let (primary, tail) = rest.split_at(entry.keys.len());
        let n = if entry.selective { entry.secondary_keys.len() } else { 0 };
        let (secondary, tail) = tail.split_at(n);
        rest = tail;
        if primary.contains(&true) && (n == 0 || match entry.selective_logic {
            0 => secondary.contains(&true),  // AND_ANY
            1 => secondary.contains(&false), // NOT_ALL
            2 => !secondary.contains(&true), // NOT_ANY
            3 => !secondary.contains(&false), // AND_ALL
            _ => return None,
        }) {
            matched_uids.push(entry.uid);
        }
    }
    #[derive(Serialize)]
    struct Matches { matched_uids: Vec<Value> }
    encode(&Matches { matched_uids })
}

#[derive(Deserialize)]
struct Search {
    query: String,
    items: Vec<Item>,
    #[serde(default = "default_limit")]
    limit: usize,
}

fn default_limit() -> usize { 50 }

#[derive(Deserialize)]
struct Item {
    id: String,
    text: String,
}

#[derive(Serialize)]
struct Hit {
    id: String,
    score: f64,
    #[serde(skip)]
    index: usize,
}

fn fuzzy_score(query: &str, text: &str) -> Option<f64> {
    if query.is_empty() {
        return Some(0.0);
    }
    let text = text.to_lowercase();
    if query == text {
        return Some(100.0);
    }
    let mut needle = query.chars().peekable();
    let mut first = None;
    for (i, c) in text.char_indices() {
        if needle.peek() != Some(&c) {
            continue;
        }
        let start = *first.get_or_insert(i);
        needle.next();
        if needle.peek().is_none() {
            let density = query.len() as f64 / (i + c.len_utf8() - start) as f64;
            let mut bonus: f64 = 0.0;
            for (at, _) in text.match_indices(query) {
                if at == 0 { bonus = 70.0; break; }
                if !text[..at].chars().next_back().is_some_and(word) { bonus = 60.0; break; }
                bonus = 40.0;
            }
            return Some(bonus + 10.0 * density + query.len() as f64 / text.len() as f64);
        }
    }
    None
}

fn fuzzy_search(input: &[u8]) -> Option<Vec<u8>> {
    let Search { query, items, limit } = serde_json::from_slice(input).ok()?;
    let query = query.trim().to_lowercase();
    let mut hits: Vec<_> = items.into_iter().enumerate().filter_map(|(index, item)| {
        Some(Hit { score: fuzzy_score(&query, &item.text)?, id: item.id, index })
    }).collect();
    let compare = |a: &Hit, b: &Hit| b.score.total_cmp(&a.score).then(a.index.cmp(&b.index));
    if limit < hits.len() {
        hits.select_nth_unstable_by(limit, compare);
        hits.truncate(limit);
    }
    hits.sort_unstable_by(compare);
    encode(&hits)
}

fn card_text(input: &[u8]) -> Option<String> {
    let mut rest = input.strip_prefix(b"\x89PNG\r\n\x1a\n")?;
    let mut cards = [None, None];
    loop {
        let len = u32::from_be_bytes(rest.get(..4)?.try_into().ok()?) as usize;
        let end = len.checked_add(12)?;
        let chunk = rest.get(..end)?;
        let crc_at = end - 4;
        if chunk[crc_at..] != crc32fast::hash(&chunk[4..crc_at]).to_be_bytes() {
            return None;
        }
        match &chunk[4..8] {
            b"IEND" if len == 0 => break,
            b"IEND" => return None,
            b"tEXt" => {
                let data = &chunk[8..crc_at];
                if let Some(n) = data.iter().position(|&b| b == 0) {
                    let key = &data[..n];
                    let v3 = key.eq_ignore_ascii_case(b"ccv3");
                    if v3 || key.eq_ignore_ascii_case(b"chara") {
                        cards[usize::from(v3)].get_or_insert(&data[n + 1..]);
                    }
                }
            }
            _ => {}
        }
        rest = &rest[end..];
    }
    cards.into_iter().rev().flatten().find_map(|encoded| {
        let text = String::from_utf8(STANDARD.decode(encoded).ok()?).ok()?;
        serde_json::from_str::<IgnoredAny>(&text).ok()?;
        Some(text)
    })
}

fn parse_png_card(input: &[u8]) -> Option<Vec<u8>> {
    encode(&card_text(input).unwrap_or_default())
}

fn parse_jsonl(input: &[u8]) -> Option<Vec<u8>> {
    let mut out = vec![b'['];
    for line in input.split(|&b| b == b'\n') {
        let Ok(text) = std::str::from_utf8(line) else { continue };
        if text.is_empty() || serde_json::from_str::<IgnoredAny>(text).is_err() {
            continue;
        }
        if out.len() > 1 { out.push(b','); }
        // Keep member order and number spelling; never round-trip through f64.
        out.extend_from_slice(line);
    }
    out.push(b']');
    Some(out)
}

#[derive(Deserialize)]
struct Macros {
    text: String,
    #[serde(default, rename = "char")]
    character: String,
    #[serde(default)]
    user: String,
    #[serde(default)]
    vars: BTreeMap<String, Value>,
}

fn substitute_macros(input: &[u8]) -> Option<Vec<u8>> {
    let m: Macros = serde_json::from_slice(input).ok()?;
    let mut out = String::with_capacity(m.text.len());
    let mut rest = m.text.as_str();
    while let Some(open) = rest.find("{{") {
        out.push_str(&rest[..open]);
        rest = &rest[open..];
        let Some(close) = rest[2..].find("}}") else { break };
        let token = &rest[2..2 + close];
        let original = &rest[..4 + close];
        rest = &rest[4 + close..];
        if token.eq_ignore_ascii_case("char") {
            out.push_str(&m.character);
        } else if token.eq_ignore_ascii_case("user") {
            out.push_str(&m.user);
        } else if token.eq_ignore_ascii_case("newline") {
            out.push('\n');
        } else if token.eq_ignore_ascii_case("trim") {
            out.truncate(out.trim_end_matches(['\r', '\n']).len());
            rest = rest.trim_start_matches(['\r', '\n']);
        } else if token.get(..8).is_some_and(|s| s.eq_ignore_ascii_case("getvar::")) {
            match m.vars.get(&token[8..]) {
                None | Some(Value::Null) => {}
                Some(Value::String(s)) => out.push_str(s),
                Some(v) => out.push_str(&v.to_string()),
            }
        } else {
            out.push_str(original);
        }
    }
    out.push_str(rest);
    #[derive(Serialize)]
    struct Expanded { text: String }
    encode(&Expanded { text: out })
}

fn sha256_hex(input: &[u8]) -> Option<Vec<u8>> {
    Some(hex::encode(Sha256::digest(input)).into_bytes())
}

fn estimate_tokens(input: &[u8]) -> Option<Vec<u8>> {
    let text = std::str::from_utf8(input).ok()?;
    let mut words = 0usize;
    let mut chars = 0usize;
    let mut gap = true;
    for c in text.chars() {
        let space = c.is_whitespace();
        words += usize::from(gap && !space);
        chars += 1;
        gap = space;
    }
    encode(&json!({ "count": words.max(input.len().div_ceil(4)), "words": words, "chars": chars }))
}

// Private on the Rust side: only the foreign caller may supply raw pointers.
mod abi {
    use super::*;
    use std::{alloc::{Layout, alloc, dealloc}, ptr, slice};

    #[unsafe(no_mangle)]
    pub extern "C" fn st_alloc(len: usize) -> *mut u8 {
        if len == 0 { return ptr::null_mut(); }
        let Ok(layout) = Layout::array::<u8>(len) else { return ptr::null_mut() };
        // Nonzero layout; null propagates allocation failure to the bridge.
        unsafe { alloc(layout) }
    }

    #[unsafe(no_mangle)]
    pub extern "C" fn st_dealloc(ptr: *mut u8, len: usize) {
        if ptr.is_null() || len == 0 { return; }
        if let Ok(layout) = Layout::array::<u8>(len) {
            // Caller transfers a live allocation with exactly this layout.
            unsafe { dealloc(ptr, layout) };
        }
    }

    #[unsafe(no_mangle)]
    pub extern "C" fn st_free_result(packed: u64) {
        st_dealloc((packed >> 32) as usize as *mut u8, packed as u32 as usize);
    }

    fn pack(bytes: Vec<u8>) -> u64 {
        // Box<[u8]> has exactly the layout st_dealloc will reconstruct.
        let bytes = bytes.into_boxed_slice();
        let len = bytes.len();
        let ptr = bytes.as_ptr();
        if len == 0 || u32::try_from(len).is_err() || u32::try_from(ptr as usize).is_err() {
            return 0;
        }
        let ptr = Box::into_raw(bytes) as *mut u8;
        ((ptr as u64) << 32) | (len as u64)
    }

    fn call(ptr: *const u8, len: usize, f: fn(&[u8]) -> Option<Vec<u8>>) -> u64 {
        let bytes = if len == 0 {
            &[]
        } else if ptr.is_null() || len > isize::MAX as usize {
            return 0;
        } else {
            // ABI contract: initialized, readable, and not mutated during this call.
            unsafe { slice::from_raw_parts(ptr, len) }
        };
        f(bytes).map_or(0, pack)
    }

    #[unsafe(no_mangle)]
    pub extern "C" fn st_scan_world_info(ptr: *const u8, len: usize) -> u64 {
        call(ptr, len, scan_world_info)
    }
    #[unsafe(no_mangle)]
    pub extern "C" fn st_fuzzy_search(ptr: *const u8, len: usize) -> u64 {
        call(ptr, len, fuzzy_search)
    }
    #[unsafe(no_mangle)]
    pub extern "C" fn st_parse_png_card(ptr: *const u8, len: usize) -> u64 {
        call(ptr, len, parse_png_card)
    }
    #[unsafe(no_mangle)]
    pub extern "C" fn st_parse_jsonl(ptr: *const u8, len: usize) -> u64 {
        call(ptr, len, parse_jsonl)
    }
    #[unsafe(no_mangle)]
    pub extern "C" fn st_substitute_macros(ptr: *const u8, len: usize) -> u64 {
        call(ptr, len, substitute_macros)
    }
    #[unsafe(no_mangle)]
    pub extern "C" fn st_sha256_hex(ptr: *const u8, len: usize) -> u64 {
        call(ptr, len, sha256_hex)
    }
    #[unsafe(no_mangle)]
    pub extern "C" fn st_estimate_tokens(ptr: *const u8, len: usize) -> u64 {
        call(ptr, len, estimate_tokens)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decoded(output: Option<Vec<u8>>) -> Value {
        serde_json::from_slice(&output.unwrap()).unwrap()
    }

    #[test]
    fn world_literals_overlap_and_respect_per_key_options() {
        let req = json!({"haystack": "bÉARs he/she", "entries": [
            {"uid": 1, "keys": ["bear", "hé"]},
            {"uid": 2, "keys": ["BÉAR"]},
            {"uid": 3, "keys": ["BÉAR"], "match_whole_words": true},
            {"uid": 4, "keys": ["he"], "match_whole_words": true},
            {"uid": 5, "keys": ["she"]}, {"uid": 6, "keys": ["he"]},
            {"uid": "case", "keys": ["bÉARs"], "case_sensitive": true},
            {"uid": 8, "keys": ["béars"], "case_sensitive": true},
            {"uid": 9, "keys": [""]}
        ]});
        assert_eq!(decoded(scan_world_info(&encode(&req).unwrap())), json!({"matched_uids": [2,4,5,6,"case"]}));
    }

    #[test]
    fn world_selective_truth_table() {
        for (text, expected) in [("p", vec![1, 2]), ("p x", vec![0, 1]), ("p x y", vec![0, 3]), ("x y", vec![])] {
            let entries: Vec<_> = (0..4).map(|logic| json!({"uid":logic, "keys":["p"],
                "selective":true, "selective_logic":logic, "secondary_keys":["x","y"]})).collect();
            let req = json!({"haystack":text,"entries":entries});
            assert_eq!(decoded(scan_world_info(&encode(&req).unwrap())), json!({"matched_uids":expected}));
        }
        let req = br#"{"haystack":"x","entries":[{"uid":1,"keys":["x"],"selective":true},{"uid":2,"keys":["x"],"secondary_keys":["no"]}]}"#;
        assert_eq!(decoded(scan_world_info(req))["matched_uids"], json!([1, 2]));
    }

    #[test]
    fn world_regex_flags_and_fallback() {
        let req = json!({"haystack":"one\nTwo/3", "entries":[
            {"uid":1,"keys":[r"/^two\/\d$/im"],"use_regex":true},
            {"uid":2,"keys":["/Two/y"],"use_regex":true},
            {"uid":3,"keys":["/one.Two/s"],"use_regex":true},
            {"uid":4,"keys":["/one/g"]}
        ]});
        assert_eq!(decoded(scan_world_info(&encode(&req).unwrap()))["matched_uids"], json!([1, 3]));
        assert!(regex_hit("/[/", "x").is_none());
        assert!(regex_hit("/x/ii", "x").is_none());
    }

    #[test]
    fn fuzzy_ranking_limits_and_stable_ties() {
        let mut req = json!({"query":"CAT", "items":[
            {"id":"sub","text":"c a t"}, {"id":"none","text":"tac"},
            {"id":"word","text":"a cat"}, {"id":"exact","text":"Cat"},
            {"id":"tie","text":"cat"}, {"id":"prefix","text":"cats"}
        ]});
        let search = |req: &Value| decoded(fuzzy_search(&encode(req).unwrap()));
        let output = search(&req);
        let hits = output.as_array().unwrap();
        let ids: Vec<_> = hits.iter().map(|h| h["id"].as_str().unwrap()).collect();
        assert_eq!(ids, ["exact", "tie", "prefix", "word", "sub"]);
        assert!(hits.windows(2).all(|p| p[0]["score"].as_f64() >= p[1]["score"].as_f64()));
        req["limit"] = json!(1);
        assert_eq!(search(&req), json!([{"id":"exact","score":100.0}]));
        req["query"] = json!("");
        assert_eq!(search(&req)[0]["id"], "sub");
        req["limit"] = json!(0);
        assert_eq!(search(&req), json!([]));
    }

    fn chunk(kind: &[u8; 4], data: &[u8]) -> Vec<u8> {
        let mut out = (data.len() as u32).to_be_bytes().to_vec();
        out.extend_from_slice(kind);
        out.extend_from_slice(data);
        let crc = crc32fast::hash(&out[4..]);
        out.extend_from_slice(&crc.to_be_bytes());
        out
    }

    #[test]
    fn png_prefers_v3_only_after_crc_and_bounds_checks() {
        let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
        let iend = chunk(b"IEND", b"");
        png.extend(chunk(b"tEXt", b"CHARA\0e30="));
        let read = |p: &[u8]| decoded(parse_png_card(p));
        assert_eq!(read(&[png.as_slice(), &iend].concat()), "{}");
        let card = r#"{ "name": "新" }"#;
        png.extend(chunk(b"tEXt", format!("ccv3\0{}", STANDARD.encode(card)).as_bytes()));
        png.extend(&iend);
        assert_eq!(read(&png), card);
        png[16] ^= 0x20; // Still a recognized keyword, but the tEXt CRC is now wrong.
        assert_eq!(read(&png), "");
        png[16] ^= 0x20;
        for len in 0..png.len() { assert_eq!(read(&png[..len]), ""); }
        let last = png.len() - 1;
        png[last] ^= 1;
        assert_eq!(read(&png), "");
        png[8..12].fill(0xff);
        assert_eq!(read(&png), "");
        for data in [b"ccv3\0?!".as_slice(), b"ccv3\0/w==", b"ccv3\0eA==", b"other\0e30="] {
            let p = [b"\x89PNG\r\n\x1a\n".as_slice(), &chunk(b"tEXt", data), &iend].concat();
            assert_eq!(read(&p), "");
        }
    }

    #[test]
    fn jsonl_skips_bad_records_without_reformatting_good_ones() {
        let lines = b"\r\n  \nnull\r\n[1,2]\n{bad}\n\xff\n{\"big\":12345678901234567890123}\nfalse";
        let out = String::from_utf8(parse_jsonl(lines).unwrap()).unwrap();
        assert_eq!(out, "[null\r,[1,2],{\"big\":12345678901234567890123},false]");
        assert_eq!(decoded(parse_jsonl(b"\n?\n[1,]\n\"\\q\"\nnull false")), json!([]));
        assert_eq!(parse_jsonl(b"1e500").unwrap().as_slice(), b"[1e500]");
    }

    #[test]
    fn macros_are_non_recursive_and_leave_extension_tokens_alone() {
        let req = json!({"text":"{{CHAR}}:{{User}}{{newline}}{{getvar::a}}\r\n{{trim}}\n {{ext::x}}{{getvar::missing}}{{getvar::n}}{{unfinished",
            "char":"{{user}}", "user":"文", "vars":{"a":"A", "n":2}});
        assert_eq!(decoded(substitute_macros(&encode(&req).unwrap())),
            json!({"text":"{{user}}:文\nA {{ext::x}}2{{unfinished"}));
        assert!(substitute_macros(b"bad").is_none());
    }

    #[test]
    fn sha256_known_vectors() {
        assert_eq!(sha256_hex(b"").unwrap().as_slice(), b"e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855");
        assert_eq!(sha256_hex(b"abc").unwrap().as_slice(), b"ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
    }

    #[test]
    fn tokens_count_scalars_and_unicode_whitespace() {
        assert_eq!(decoded(estimate_tokens(b"")), json!({"count":0,"words":0,"chars":0}));
        assert_eq!(decoded(estimate_tokens("é\u{2003}🐈".as_bytes())), json!({"count":3,"words":2,"chars":3}));
        assert!(estimate_tokens(b"\xff").is_none());
    }

    #[test]
    fn abi_empty_allocation_and_bad_request() {
        assert!(abi::st_alloc(0).is_null());
        abi::st_dealloc(std::ptr::null_mut(), 0);
        abi::st_free_result(0);
        let ptr = abi::st_alloc(1);
        assert!(!ptr.is_null());
        unsafe { ptr.write(b'?') };
        assert_eq!(abi::st_fuzzy_search(ptr, 1), 0);
        abi::st_dealloc(ptr, 1);
    }

    #[cfg(target_pointer_width = "32")]
    #[test]
    fn abi_result_handle_round_trip() {
        let handle = abi::st_parse_jsonl(std::ptr::null(), 0);
        assert_ne!(handle, 0);
        let out = unsafe { std::slice::from_raw_parts((handle >> 32) as *const u8, handle as u32 as usize) };
        assert_eq!(out, b"[]");
        abi::st_free_result(handle);
    }
}
