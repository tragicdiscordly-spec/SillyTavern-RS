use anyhow::{Context, Result, bail, ensure};
use std::{cmp::Reverse, collections::{BinaryHeap, HashMap}, path::Path};

// ModelProto is proto2: absent fields have schema defaults, not necessarily zero.
enum Wire<'a> { Int(u64), Bytes(&'a [u8]), Fixed32(u32), Fixed64 }

fn take<'a>(input: &mut &'a [u8], n: usize) -> Result<&'a [u8]> {
    let (a, b) = input.split_at_checked(n).context("truncated ModelProto")?;
    *input = b;
    Ok(a)
}

fn varint(input: &mut &[u8]) -> Result<u64> {
    let mut result = 0;
    for shift in (0..64).step_by(7) {
        let b = take(input, 1)?[0];
        ensure!(shift != 63 || b <= 1, "overflowing varint");
        result |= u64::from(b & 127) << shift;
        if b < 128 { return Ok(result); }
    }
    bail!("invalid varint")
}

fn fields<'a>(mut data: &'a [u8], mut visit: impl FnMut(u64, Wire<'a>) -> Result<()>) -> Result<()> {
    while !data.is_empty() {
        let tag = varint(&mut data)?;
        ensure!(tag >> 3 != 0, "invalid protobuf tag");
        let value = match tag & 7 {
            0 => Wire::Int(varint(&mut data)?),
            1 => { take(&mut data, 8)?; Wire::Fixed64 }
            2 => { let n = usize::try_from(varint(&mut data)?)?; Wire::Bytes(take(&mut data, n)?) }
            5 => Wire::Fixed32(u32::from_le_bytes(take(&mut data, 4)?.try_into()?)),
            _ => bail!("invalid ModelProto wire type"),
        };
        visit(tag >> 3, value)?;
    }
    Ok(())
}

struct Piece { text: String, score: f32, kind: u64 }

// SentencePiece's precompiled_charsmap is a LE Darts double-array trie followed
// by NUL-terminated replacement strings. Prefer the longest matching prefix.
#[derive(Default)]
struct CharMap { units: Vec<u32>, strings: Vec<u8> }

impl CharMap {
    fn parse(mut data: &[u8]) -> Result<Self> {
        if data.is_empty() { return Ok(Self::default()); }
        let size = u32::from_le_bytes(take(&mut data, 4)?.try_into()?) as usize;
        ensure!(size > 0 && size % 4 == 0, "invalid normalization trie");
        let units = take(&mut data, size)?.chunks_exact(4)
            .map(|w| u32::from_le_bytes([w[0], w[1], w[2], w[3]])).collect();
        Ok(Self { units, strings: data.to_vec() })
    }

    fn prefix(&self, input: &str) -> Option<(usize, &str)> {
        let offset = |u: u32| ((u >> 10) << ((u & 512) >> 6)) as usize;
        let mut node = offset(*self.units.first()?);
        let mut best = None;
        for (i, b) in input.bytes().enumerate() {
            node ^= b as usize;
            let Some(&u) = self.units.get(node) else { break };
            if u & 0x800000ff != u32::from(b) { break; }
            node ^= offset(u);
            if u & 256 != 0 && input.is_char_boundary(i + 1) {
                let pos = (*self.units.get(node)? & 0x7fffffff) as usize;
                let tail = self.strings.get(pos..)?;
                best = Some((i + 1, std::str::from_utf8(&tail[..tail.iter().position(|&x| x == 0)?]).ok()?));
            }
        }
        best
    }
}

pub struct SentencePiece {
    pieces: Vec<Piece>, ids: HashMap<String, u32>, max_len: usize,
    users: HashMap<u8, Vec<u32>>, bytes: [Option<u32>; 256], byte_fallback: bool,
    model_type: u64, unk: u32, bos: i32, eos: i32, unk_surface: String, unk_score: f32,
    prefix: bool, suffix: bool, trim: bool, escape: bool, map: CharMap,
}

impl SentencePiece {
    pub fn load(path: &Path) -> Result<Self> { Self::parse(&std::fs::read(path)?) }

    fn parse(data: &[u8]) -> Result<Self> {
        use Wire::*;
        let mut m = Self {
            pieces: vec![], ids: HashMap::new(), users: HashMap::new(), bytes: [None; 256],
            max_len: 0, byte_fallback: false, model_type: 1, unk: 0, bos: 1, eos: 2,
            unk_surface: " ⁇ ".into(), unk_score: f32::INFINITY,
            prefix: true, suffix: false, trim: true, escape: true, map: CharMap::default(),
        };
        fields(data, |tag, v| {
            match (tag, v) {
                (1, Bytes(piece)) => {
                    let mut p = Piece { text: String::new(), score: 0., kind: 1 };
                    fields(piece, |k, v| { match (k, v) {
                        (1, Bytes(s)) => p.text = std::str::from_utf8(s)?.to_owned(),
                        (2, Fixed32(s)) => p.score = f32::from_bits(s),
                        (3, Int(t)) => p.kind = t,
                        _ => (),
                    } Ok(()) })?;
                    ensure!(!p.text.is_empty() && p.score.is_finite(), "invalid SentencePiece");
                    let id = u32::try_from(m.pieces.len())?;
                    match p.kind {
                        1 | 5 => {
                            m.max_len = m.max_len.max(p.text.len());
                            m.ids.insert(p.text.clone(), id);
                            if p.kind == 1 { m.unk_score = m.unk_score.min(p.score); }
                        }
                        4 => m.users.entry(p.text.as_bytes()[0]).or_default().push(id),
                        6 => {
                            let hex = p.text.strip_prefix("<0x").and_then(|s| s.strip_suffix('>')).context("invalid byte piece")?;
                            m.bytes[u8::from_str_radix(hex, 16)? as usize] = Some(id);
                        }
                        _ => (),
                    }
                    m.pieces.push(p);
                }
                (2, Bytes(spec)) => fields(spec, |k, v| { match (k, v) {
                    (3, Int(t)) => m.model_type = t,
                    (24, Int(v)) => m.suffix = v != 0,
                    (35, Int(v)) => m.byte_fallback = v != 0,
                    (40, Int(v)) => m.unk = v as u32,
                    (41, Int(v)) => m.bos = v as i32,
                    (42, Int(v)) => m.eos = v as i32,
                    (44, Bytes(s)) => m.unk_surface = std::str::from_utf8(s)?.into(),
                    _ => (),
                } Ok(()) })?,
                (3, Bytes(norm)) => fields(norm, |k, v| { match (k, v) {
                    (2, Bytes(b)) => m.map = CharMap::parse(b)?,
                    (3, Int(v)) => m.prefix = v != 0,
                    (4, Int(v)) => m.trim = v != 0,
                    (5, Int(v)) => m.escape = v != 0,
                    _ => (),
                } Ok(()) })?,
                _ => (),
            }
            Ok(())
        })?;
        ensure!(matches!(m.model_type, 1 | 2) && (m.unk as usize) < m.pieces.len(), "unsupported SentencePiece model");
        ensure!(!m.byte_fallback || m.bytes.iter().all(Option::is_some), "incomplete byte vocabulary");
        for group in m.users.values_mut() { group.sort_by_key(|&id| Reverse(m.pieces[id as usize].text.len())); }
        m.unk_score -= 10.;
        Ok(m)
    }

    fn user(&self, s: &str) -> Option<u32> {
        self.users.get(s.as_bytes().first()?)?.iter().copied().find(|&id| s.starts_with(&self.pieces[id as usize].text))
    }

    fn normalize(&self, mut input: &str) -> String {
        let mut raw = String::new();
        while !input.is_empty() {
            let (len, replacement) = if let Some(id) = self.user(input) {
                let s = &self.pieces[id as usize].text;
                (s.len(), s.as_str())
            } else if let Some(hit) = self.map.prefix(input) { hit }
            else { let n = input.chars().next().unwrap().len_utf8(); (n, &input[..n]) };
            raw.push_str(replacement);
            input = &input[len..];
        }
        if self.trim {
            raw = raw.split(' ').filter(|s| !s.is_empty()).collect::<Vec<_>>().join(" ");
        }
        if !raw.is_empty() && self.prefix {
            if self.suffix { raw.push(' '); } else { raw.insert(0, ' '); }
        }
        if self.escape { raw.replace(' ', "▁") } else { raw }
    }

    // Return byte ranges into the normalized surface, even for OOV pieces.
    fn unigram(&self, s: &str, base: usize, out: &mut Vec<(u32, usize, usize)>) {
        let mut dp = vec![(f32::NEG_INFINITY, 0usize, self.unk); s.len() + 1];
        dp[0].0 = 0.;
        for (i, ch) in s.char_indices() {
            let score = dp[i].0;
            let mut single = false;
            for end in i+1..=s.len().min(i + self.max_len) {
                let Some(&id) = s.get(i..end).and_then(|p| self.ids.get(p)) else { continue };
                let p = &self.pieces[id as usize];
                if p.kind != 1 { continue; }
                single |= end == i + ch.len_utf8();
                let next = score + p.score;
                if next > dp[end].0 { dp[end] = (next, i, id); }
            }
            let end = i + ch.len_utf8();
            if !single && score + self.unk_score > dp[end].0 { dp[end] = (score + self.unk_score, i, self.unk); }
        }
        let start = out.len();
        let mut end = s.len();
        while end > 0 {
            let (_, i, id) = dp[end];
            out.push((id, base + i, base + end));
            end = i;
        }
        out[start..].reverse();
    }

    fn bpe(&self, s: &str, base: usize, out: &mut Vec<(u32, usize, usize)>) {
        // Linked live spans; heap entries carry the previous end to discard stale pairs.
        let mut spans: Vec<_> = s.char_indices().enumerate().map(|(i,(at,c))| (at, at+c.len_utf8(), i.wrapping_sub(1), i+1)).collect();
        let mut heap = BinaryHeap::new();
        let candidate = |i: usize, spans: &[(usize,usize,usize,usize)]| {
            let &(start, _, _, j) = spans.get(i)?;
            let end = spans.get(j)?.1;
            let &id = self.ids.get(&s[start..end])?;
            let bits = self.pieces[id as usize].score.to_bits();
            let rank = if bits >> 31 == 0 { bits ^ 0x80000000 } else { !bits };
            Some((rank, Reverse(i), end, id))
        };
        for i in 0..spans.len() { heap.extend(candidate(i, &spans)); }
        let mut unused = HashMap::new();
        while let Some((_, Reverse(i), end, id)) = heap.pop() {
            let (at, mid, prev, j) = spans[i];
            if at == mid || j >= spans.len() || spans[j].1 != end { continue; }
            if self.pieces[id as usize].kind == 5 { unused.insert((at,end), mid); }
            let next = spans[j].3;
            spans[i].1 = end;
            spans[i].3 = next;
            spans[j].0 = end;
            if next < spans.len() { spans[next].2 = i; }
            heap.extend(candidate(prev, &spans));
            heap.extend(candidate(i, &spans));
        }
        let mut pending = Vec::new();
        for (at,end,_,_) in spans {
            if at == end { continue; }
            pending.push((at,end));
            while let Some((lo,hi)) = pending.pop() {
                if let Some(&mid) = unused.get(&(lo,hi)) {
                    pending.push((mid,hi)); pending.push((lo,mid));
                } else {
                    out.push((self.ids.get(&s[lo..hi]).copied().unwrap_or(self.unk), base+lo, base+hi));
                }
            }
        }
    }

    fn encode(&self, text: &str, mut emit: impl FnMut(u32, &str)) {
        let s = self.normalize(text);
        let mut spans = Vec::new();
        let segment = |a, b, out: &mut Vec<_>| {
            if self.model_type == 1 { self.unigram(&s[a..b], a, out); }
            else { self.bpe(&s[a..b], a, out); }
        };
        let (mut start, mut i) = (0, 0);
        while i < s.len() {
            if let Some(id) = self.user(&s[i..]) {
                segment(start, i, &mut spans);
                start = i + self.pieces[id as usize].text.len();
                spans.push((id, i, start));
                i = start;
            } else { i += s[i..].chars().next().unwrap().len_utf8(); }
        }
        segment(start, s.len(), &mut spans);
        let mut iter = spans.into_iter().peekable();
        while let Some((id, at, mut end)) = iter.next() {
            if id == self.unk && self.byte_fallback {
                for b in s[at..end].bytes() {
                    let byte = self.bytes[b as usize].unwrap();
                    emit(byte, &self.pieces[byte as usize].text);
                }
            } else {
                if id == self.unk {
                    while iter.peek().is_some_and(|x| x.0 == id) { end = iter.next().unwrap().2; }
                }
                emit(id, &s[at..end]);
            }
        }
    }

    pub fn encode_ids(&self, text: &str) -> Vec<u32> {
        let mut ids = vec![]; self.encode(text, |id, _| ids.push(id)); ids
    }
    #[allow(dead_code)]
    pub fn encode_pieces(&self, text: &str) -> Vec<String> {
        let mut pieces = vec![]; self.encode(text, |_, s| pieces.push(s.to_owned())); pieces
    }
    pub fn encode_with_pieces(&self, text: &str) -> (Vec<u32>, Vec<String>) {
        let (mut ids, mut pieces) = (vec![], vec![]);
        self.encode(text, |id, s| { ids.push(id); pieces.push(s.to_owned()); });
        (ids, pieces)
    }

    pub fn decode_id(&self, id: u32) -> Option<String> { self.decode_ids(&[id]) }
    pub fn decode_ids(&self, ids: &[u32]) -> Option<String> {
        let mut output = Vec::new();
        let mut beginning = true;
        for &id in ids {
            let p = self.pieces.get(id as usize)?;
            match p.kind {
                2 => output.extend_from_slice(self.unk_surface.as_bytes()),
                3 => continue,
                6 => output.push(u8::from_str_radix(p.text.get(3..5)?, 16).ok()?),
                _ => {
                    let text = if beginning && (self.prefix || self.trim) && !self.suffix {
                        p.text.strip_prefix('▁').unwrap_or(&p.text)
                    } else { &p.text };
                    output.extend_from_slice(text.replace('▁', " ").as_bytes());
                }
            }
            beginning = false;
        }
        Some(String::from_utf8_lossy(&output).into_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_truncated_wire_data() {
        for bytes in [&[0x0a, 0x80][..], &[0x0a, 2, 0x0a], &[0xff; 12]] { assert!(SentencePiece::parse(bytes).is_err()); }
    }

    #[test]
    fn viterbi_is_not_a_greedy_merge() {
        let mut proto = Vec::new();
        for (text, score, kind) in [("<unk>",0f32,2), ("a",-10.,1), ("b",-2.,1), ("c",-1.,1), ("ab",-3.,1), ("bc",-2.,1)] {
            let mut p = vec![10, text.len() as u8];
            p.extend_from_slice(text.as_bytes()); p.push(21); p.extend(score.to_le_bytes()); p.extend([24,kind]);
            proto.extend([10,p.len() as u8]); proto.extend(p);
        }
        proto.extend([26,2,24,0]); // No dummy prefix in this miniature vocabulary.
        let unigram = SentencePiece::parse(&proto).unwrap();
        assert_eq!(unigram.encode_ids("abc"), [4,3]);
        assert_eq!(unigram.encode_pieces("xyz"), ["xyz"]);
        proto.extend([18,2,24,2]);
        let bpe = SentencePiece::parse(&proto).unwrap();
        assert_eq!(bpe.encode_ids("abc"), [1,5]);
    }

    #[test]
    fn bundled_llama_byte_fallback_and_dummy_prefix() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let primary = root.join("../../src/tokenizers/llama.model");
        let path = if primary.exists() { primary } else { root.join("../../.reference_st/src/tokenizers/llama.model") };
        let m = SentencePiece::load(&path).unwrap();
        for text in ["", "hello world", "  repeated  spaces", "x\u{10ffff}y"] {
            let ids = m.encode_ids(text);
            assert_eq!(m.decode_ids(&ids).as_deref(), Some(text));
            assert_eq!(m.encode_pieces(text).len(), ids.len());
        }
    }
}
