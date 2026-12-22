//! Byte-level BPE, as the model file carries it.
//!
//! A tokeniser is not a detail a forward pass can be demonstrated without. The
//! model has no notion of text: it takes an integer and produces a distribution
//! over integers, and every claim about what it "said" is a claim about this
//! file being right. A tokeniser that is subtly wrong produces a model that
//! answers *almost* sensibly, which is the failure that looks most like success.
//!
//! # Byte-level, and why the vocabulary looks like that
//!
//! Every byte is first mapped to a printable character, so that a vocabulary is
//! a set of ordinary strings and no entry is ever an unprintable byte or a
//! newline. That is why a space appears as `Ġ` and a newline as `Ċ` in the
//! token list — those are the substitutes, not the model being strange. The
//! same table run backwards turns generated tokens back into bytes.
//!
//! # The pre-tokeniser
//!
//! Before any merging, text is cut into pieces that merges may not cross —
//! otherwise `the cat` could merge across the space and the model would see a
//! token it was never trained on. The reference implementation expresses the
//! cuts as one regular expression with a lookahead in it; the rules are
//! implemented directly here instead, because the `regex` crate has no
//! lookahead and pulling in one that does, for six rules, is a poor trade.
//!
//! What that costs is stated rather than hidden: this handles the cases an
//! English prompt is made of, and a language whose words are not separated by
//! spaces would be cut differently here than by the reference.

use alloc::string::{String, ToString};
use alloc::vec::Vec;

// hashbrown's map is the standard library's, and works without it.
use hashbrown::HashMap;

/// A vocabulary and its merge rules.
pub struct Tokenizer {
    /// Token string to id.
    ids: HashMap<String, u32>,
    /// Id to token string, for decoding.
    tokens: Vec<String>,
    /// A merge rule's rank. Lower is applied first, which is what makes BPE
    /// deterministic.
    merges: HashMap<(String, String), u32>,
    /// Byte value to its printable stand-in, and back.
    to_char: [char; 256],
    from_char: HashMap<char, u8>,
    /// The most digits one pre-tokenised piece may hold: three for Llama 3's
    /// rules, one for Qwen's.
    digits: usize,
}

/// Which family's pre-tokenisation rules the vocabulary was trained with.
///
/// The model file names it (`tokenizer.ggml.pre`). The two families differ
/// in one rule that matters for an English prompt: Llama 3 cuts numbers into
/// runs of up to three digits and Qwen into single digits, so the same year
/// is one token to one and four to the other.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pre {
    /// Llama 3's rules (`llama-bpe`), and the default for a file that does
    /// not say.
    Llama3,
    /// Qwen 2 and 3's rules (`qwen2`).
    Qwen2,
}

impl Pre {
    /// The rules a file's `tokenizer.ggml.pre` names; Llama 3's when it names
    /// none this knows.
    pub fn from_name(name: Option<&str>) -> Self {
        match name {
            Some("qwen2") => Self::Qwen2,
            _ => Self::Llama3,
        }
    }

    fn digits(self) -> usize {
        match self {
            Self::Llama3 => 3,
            Self::Qwen2 => 1,
        }
    }
}

impl Tokenizer {
    /// Build from the token list and merge list a GGUF carries, cutting text
    /// by Llama 3's rules.
    pub fn new(tokens: &[String], merges: &[String]) -> Self {
        Self::with_pre(tokens, merges, Pre::Llama3)
    }

    /// The same, cutting text by `pre`'s rules.
    pub fn with_pre(tokens: &[String], merges: &[String], pre: Pre) -> Self {
        let mut ids = HashMap::with_capacity(tokens.len());
        for (id, token) in tokens.iter().enumerate() {
            // First writer wins. A vocabulary should have no duplicates, and if
            // it has one the lower id is the one the model was trained to emit.
            ids.entry(token.clone()).or_insert(id as u32);
        }

        let mut rules = HashMap::with_capacity(merges.len());
        for (rank, rule) in merges.iter().enumerate() {
            if let Some((left, right)) = rule.split_once(' ') {
                rules.insert((left.to_string(), right.to_string()), rank as u32);
            }
        }

        let (to_char, from_char) = byte_char_tables();

        Self {
            ids,
            tokens: tokens.to_vec(),
            merges: rules,
            to_char,
            from_char,
            digits: pre.digits(),
        }
    }

    /// How many tokens the vocabulary has.
    pub fn len(&self) -> usize {
        self.tokens.len()
    }

    /// Whether it has none.
    pub fn is_empty(&self) -> bool {
        self.tokens.is_empty()
    }

    /// The id of a token named exactly `token`, if there is one.
    ///
    /// This is how the special tokens are found — `<|begin_of_text|>` and the
    /// rest — rather than by trusting the ids in the file's metadata. The model
    /// used here carries `bos_token_id = 1`, which is not where its beginning
    /// marker actually is; a name is checkable and a number is not.
    pub fn id_of(&self, token: &str) -> Option<u32> {
        self.ids.get(token).copied()
    }

    /// Encode `text` into token ids.
    ///
    /// Special tokens are not recognised in the text: whatever is here is
    /// treated as ordinary characters. Control tokens are added by the caller,
    /// by id, which is the only way to be sure a prompt cannot smuggle one in.
    pub fn encode(&self, text: &str) -> Vec<u32> {
        let mut out = Vec::new();
        for piece in pre_tokenize(text, self.digits) {
            // Every byte to its stand-in character, then BPE over those.
            let mut symbols: Vec<String> = piece
                .bytes()
                .map(|b| self.to_char[b as usize].to_string())
                .collect();
            self.merge(&mut symbols);
            for symbol in symbols {
                match self.ids.get(&symbol) {
                    Some(id) => out.push(*id),
                    // A symbol with no id means the merges produced something
                    // the vocabulary does not contain, which cannot happen for
                    // a consistent pair of lists. Dropping it silently would
                    // shift every downstream position, so it is worth being
                    // loud about in a way a reader will see.
                    None => debug_assert!(false, "no id for token {symbol:?}"),
                }
            }
        }
        out
    }

    /// Apply merge rules until none applies.
    ///
    /// The lowest-ranked applicable merge, repeatedly; among equal ranks, the
    /// leftmost. Not simply the leftmost: rank order is what makes the result
    /// independent of where in the word the merge happens to be, and it is
    /// what the model was trained against.
    ///
    /// In O(n log n) for a piece of n bytes, not the O(n^2) of rescanning
    /// every pair after every merge. The difference is a guardrail as much as
    /// a speed-up: a pre-token is a whole run of letters, so a prompt of one
    /// 64 KiB word -- an agent's to send, and an inference server's to
    /// tokenize before it can know the prompt is too long -- was a pass over
    /// every pair, two allocations each, per merge: 0.7 s for 4 KiB, 3.8 s
    /// for 8 KiB, 19.1 s for 16 KiB (release build), so about eight minutes
    /// of a server's only processor, which every other agent waited out.
    ///
    /// Each symbol keeps the index of the byte it starts at, and the symbols
    /// form a linked list in that order. Candidate pairs wait in a min-heap
    /// ordered by (rank, left index), which is (rank, position) because the
    /// list never reorders. A merge only lengthens its left symbol and removes
    /// its right one, so an entry is still the pair it was pushed as exactly
    /// when both symbols are alive, adjacent, and as long as they were then;
    /// any other entry is stale and skipped.
    fn merge(&self, symbols: &mut Vec<String>) {
        use alloc::collections::BinaryHeap;
        use core::cmp::Reverse;

        let n = symbols.len();
        if n < 2 {
            return;
        }
        const NONE: usize = usize::MAX;
        let mut parts: Vec<Option<String>> =
            core::mem::take(symbols).into_iter().map(Some).collect();
        let mut next: Vec<usize> = (1..=n).map(|i| if i == n { NONE } else { i }).collect();
        let mut prev: Vec<usize> = (0..n).map(|i| if i == 0 { NONE } else { i - 1 }).collect();
        // Reverse((rank, left, left length, right, right length)).
        let mut heap: BinaryHeap<Reverse<(u32, usize, usize, usize, usize)>> = BinaryHeap::new();

        let rank_of =
            |parts: &[Option<String>], left: usize, right: usize| -> Option<(u32, usize, usize)> {
                let (a, b) = (parts[left].as_ref()?, parts[right].as_ref()?);
                let rank = *self.merges.get(&(a.clone(), b.clone()))?;
                Some((rank, a.len(), b.len()))
            };
        let push =
            |heap: &mut BinaryHeap<_>, parts: &[Option<String>], left: usize, right: usize| {
                if left != NONE && right != NONE {
                    if let Some((rank, left_len, right_len)) = rank_of(parts, left, right) {
                        heap.push(Reverse((rank, left, left_len, right, right_len)));
                    }
                }
            };

        for i in 0..n - 1 {
            push(&mut heap, &parts, i, i + 1);
        }
        while let Some(Reverse((_, left, left_len, right, right_len))) = heap.pop() {
            let current = next[left] == right
                && parts[left].as_ref().is_some_and(|s| s.len() == left_len)
                && parts[right].as_ref().is_some_and(|s| s.len() == right_len);
            if !current {
                continue;
            }
            let absorbed = parts[right].take().expect("checked alive");
            parts[left]
                .as_mut()
                .expect("checked alive")
                .push_str(&absorbed);
            next[left] = next[right];
            if next[left] != NONE {
                prev[next[left]] = left;
            }
            push(&mut heap, &parts, prev[left], left);
            push(&mut heap, &parts, left, next[left]);
        }

        let mut at = 0;
        while at != NONE {
            symbols.push(parts[at].take().expect("on the list, so alive"));
            at = next[at];
        }
    }

    /// The merge loop as it was, rescanning every pair after every merge:
    /// the reference [`Self::merge`] must agree with.
    #[cfg(test)]
    fn merge_by_rescanning(&self, symbols: &mut Vec<String>) {
        loop {
            let mut best: Option<(usize, u32)> = None;
            for i in 0..symbols.len().saturating_sub(1) {
                let pair = (symbols[i].clone(), symbols[i + 1].clone());
                if let Some(&rank) = self.merges.get(&pair) {
                    if best.is_none_or(|(_, current)| rank < current) {
                        best = Some((i, rank));
                    }
                }
            }
            let Some((at, _)) = best else { return };
            let joined = alloc::format!("{}{}", symbols[at], symbols[at + 1]);
            symbols[at] = joined;
            symbols.remove(at + 1);
        }
    }

    /// Turn token ids back into text.
    ///
    /// Lossy at the edges by construction: a single token can be half of a
    /// multi-byte character, so the bytes are gathered first and decoded once
    /// at the end rather than per token.
    pub fn decode(&self, ids: &[u32]) -> String {
        String::from_utf8_lossy(&self.decode_bytes(ids)).into_owned()
    }

    /// The bytes `ids` stand for, before they are read as UTF-8.
    ///
    /// What a stream wants: one byte-level token can end partway through a
    /// character, and decoding it alone as text would print a replacement
    /// character where the next token completes a real one.
    pub fn decode_bytes(&self, ids: &[u32]) -> Vec<u8> {
        let mut bytes = Vec::new();
        for id in ids {
            let Some(token) = self.tokens.get(*id as usize) else {
                continue;
            };
            for ch in token.chars() {
                // A character with no reverse mapping belongs to a special
                // token such as `<|eot_id|>`, which is not byte-level text.
                // Skipped rather than rendered, because printing the marker is
                // not what the model said.
                if let Some(byte) = self.from_char.get(&ch) {
                    bytes.push(*byte);
                }
            }
        }
        bytes
    }
}

/// The byte-to-character substitution, and its inverse.
///
/// Printable ASCII and the two printable Latin-1 ranges stand for themselves;
/// everything else is displaced to U+0100 and upwards, in order. The exact
/// table matters — it is part of the vocabulary the model was trained with, not
/// a convention this file is free to choose.
fn byte_char_tables() -> ([char; 256], HashMap<char, u8>) {
    let mut to_char = ['\0'; 256];
    let mut taken = [false; 256];

    // The bytes that are already printable and unambiguous.
    for b in b'!'..=b'~' {
        to_char[b as usize] = b as char;
        taken[b as usize] = true;
    }
    for b in 0xA1u8..=0xAC {
        to_char[b as usize] = b as char;
        taken[b as usize] = true;
    }
    for b in 0xAEu8..=0xFF {
        to_char[b as usize] = b as char;
        taken[b as usize] = true;
    }

    // Everything else, displaced in order.
    let mut next = 0u32;
    for b in 0..256usize {
        if !taken[b] {
            to_char[b] = char::from_u32(256 + next).expect("inside the BMP");
            next += 1;
        }
    }

    let mut from_char = HashMap::with_capacity(256);
    for (b, ch) in to_char.iter().enumerate() {
        from_char.insert(*ch, b as u8);
    }
    (to_char, from_char)
}

/// Cut `text` into pieces that a merge may not cross.
///
/// The reference rules, in the reference order:
///
/// 1. an English contraction — `'s`, `'t`, `'re`, `'ve`, `'m`, `'ll`, `'d`
/// 2. an optional leading non-letter, non-digit, then a run of letters
/// 3. one to three digits
/// 4. an optional leading space, then a run of punctuation, then any newlines
/// 5. a run of newlines
/// 6. a run of spaces, keeping the last one for the word that follows
fn pre_tokenize(text: &str, max_digits: usize) -> Vec<String> {
    let chars: Vec<char> = text.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;

    while i < chars.len() {
        let start = i;

        // 1. A contraction.
        if chars[i] == '\'' {
            if let Some(len) = contraction(&chars[i..]) {
                i += len;
                out.push(chars[start..i].iter().collect());
                continue;
            }
        }

        // 2. An optional single leading non-alphanumeric, then letters.
        let lead = usize::from(
            !chars[i].is_alphanumeric() && !chars[i].is_whitespace() && chars[i] != '\'',
        );
        if i + lead < chars.len() && chars[i + lead].is_alphabetic() {
            i += lead;
            while i < chars.len() && chars[i].is_alphabetic() {
                i += 1;
            }
            out.push(chars[start..i].iter().collect());
            continue;
        }
        // The same, with a space in front — which is the ordinary case for
        // every word after the first.
        if chars[i] == ' ' && i + 1 < chars.len() && chars[i + 1].is_alphabetic() {
            i += 1;
            while i < chars.len() && chars[i].is_alphabetic() {
                i += 1;
            }
            out.push(chars[start..i].iter().collect());
            continue;
        }

        // 3. Digits, at most `max_digits` at a time, and never with the space
        // in front: both families' rules leave that space a piece of its own.
        if chars[i].is_ascii_digit() {
            let mut taken = 0;
            while i < chars.len() && chars[i].is_ascii_digit() && taken < max_digits {
                i += 1;
                taken += 1;
            }
            out.push(chars[start..i].iter().collect());
            continue;
        }

        // 4. Punctuation, optionally with one space in front, then newlines.
        let space = usize::from(chars[i] == ' ');
        if i + space < chars.len() && is_punctuation(chars[i + space]) {
            i += space;
            while i < chars.len() && is_punctuation(chars[i]) {
                i += 1;
            }
            while i < chars.len() && (chars[i] == '\r' || chars[i] == '\n') {
                i += 1;
            }
            out.push(chars[start..i].iter().collect());
            continue;
        }

        // 5. Newlines.
        if chars[i] == '\r' || chars[i] == '\n' {
            while i < chars.len() && (chars[i] == '\r' || chars[i] == '\n') {
                i += 1;
            }
            out.push(chars[start..i].iter().collect());
            continue;
        }

        // 6. Whitespace. A run of spaces before a word keeps its last space for
        // that word, which is what makes " the" one token rather than two.
        // (Whether the run is followed by anything is what decides it; the
        // check this replaced asked whether the run's own last character was
        // whitespace, which it always is, so a run before a word was never
        // split and `a  b` reached the merges as `a`, `  `, `b`.)
        if chars[i].is_whitespace() {
            while i < chars.len() && chars[i].is_whitespace() {
                i += 1;
            }
            if i < chars.len() && i - start > 1 {
                // Leave the last one for the next piece: a word or punctuation
                // takes it, and a digit, which does not, leaves it a piece by
                // itself.
                i -= 1;
            }
            out.push(chars[start..i].iter().collect());
            continue;
        }

        // Anything else, one character at a time, so this always terminates.
        i += 1;
        out.push(chars[start..i].iter().collect());
    }

    out
}

fn is_punctuation(ch: char) -> bool {
    !ch.is_alphanumeric() && !ch.is_whitespace()
}

/// How many characters of an English contraction start `chars`, if any.
fn contraction(chars: &[char]) -> Option<usize> {
    const FORMS: [&str; 7] = ["'s", "'t", "'re", "'ve", "'m", "'ll", "'d"];
    let text: String = chars.iter().take(3).collect::<String>().to_lowercase();
    FORMS
        .iter()
        .filter(|form| text.starts_with(*form))
        .map(|form| form.chars().count())
        .max()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A tokenizer over single-letter symbols with rules that overlap,
    /// chain and tie, which is where a merge order can go wrong.
    fn letters() -> Tokenizer {
        let rules = [
            "a a", "b c", "a b", "aa a", "c c", "b a", "ab c", "aa aa", "cc c", "ba a", "abc a",
            "c a", "aaa a", "bc bc", "a c",
        ];
        let rules: Vec<String> = rules.iter().map(|r| r.to_string()).collect();
        Tokenizer::new(&[], &rules)
    }

    /// The heap merge gives exactly what rescanning gives, on every string
    /// of a few thousand random ones over an alphabet the rules overlap on.
    #[test]
    fn the_heap_merge_agrees_with_rescanning() {
        let tokenizer = letters();
        let mut state = 0x9E37_79B9_7F4A_7C15u64;
        let mut merged = 0;
        for case in 0..4000 {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            let len = (state % 40) as usize;
            let mut word = Vec::with_capacity(len);
            let mut x = state;
            for _ in 0..len {
                x = x
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                word.push(["a", "b", "c"][(x >> 33) as usize % 3].to_string());
            }
            let mut fast = word.clone();
            let mut slow = word.clone();
            tokenizer.merge(&mut fast);
            tokenizer.merge_by_rescanning(&mut slow);
            assert_eq!(fast, slow, "case {case}: {word:?}");
            if fast.len() + 2 <= word.len() {
                merged += 1;
            }
        }
        // Not vacuous: most cases took at least two merges.
        assert!(merged > 3000, "only {merged} of 4000 cases merged twice");
    }

    /// One 64 KiB word -- the most a vsock frame carries -- merges in well
    /// under a second; rescanning it took minutes.
    #[test]
    fn a_64_kib_word_merges_quickly() {
        let tokenizer = letters();
        for letter in ["a", "b", "c"] {
            let mut word: Vec<String> = (0..64 * 1024).map(|_| letter.to_string()).collect();
            let started = std::time::Instant::now();
            tokenizer.merge(&mut word);
            assert!(
                started.elapsed() < std::time::Duration::from_secs(2),
                "{letter}: {:?}",
                started.elapsed()
            );
            assert_eq!(word.concat().len(), 64 * 1024, "no byte lost or gained");
        }
    }

    #[test]
    fn the_byte_table_is_a_bijection() {
        let (to_char, from_char) = byte_char_tables();
        assert_eq!(from_char.len(), 256, "every byte needs its own character");
        for b in 0..256usize {
            assert_eq!(from_char[&to_char[b]], b as u8);
        }
    }

    /// The one that matters for a prompt: a space belongs to the word after it.
    #[test]
    fn a_space_joins_the_word_that_follows() {
        assert_eq!(pre_tokenize("the cat", 3), vec!["the", " cat"]);
    }

    #[test]
    fn punctuation_is_its_own_piece() {
        assert_eq!(
            pre_tokenize("hi, there!", 3),
            vec!["hi", ",", " there", "!"]
        );
    }

    #[test]
    fn digits_come_in_threes_at_most() {
        assert_eq!(pre_tokenize("12345", 3), vec!["123", "45"]);
    }

    /// Qwen's rules take digits one at a time.
    #[test]
    fn qwen_cuts_digits_singly() {
        assert_eq!(pre_tokenize("2026", 1), vec!["2", "0", "2", "6"]);
    }

    /// A run of spaces gives its last one to the word after it.
    #[test]
    fn a_run_of_spaces_gives_its_last_to_the_word() {
        assert_eq!(pre_tokenize("a   b", 3), vec!["a", "  ", " b"]);
        assert_eq!(pre_tokenize("a   ", 3), vec!["a", "   "]);
    }

    /// Neither family's rules give a number the space in front of it.
    #[test]
    fn a_space_before_a_number_is_its_own_piece() {
        assert_eq!(pre_tokenize("in 2026", 3), vec!["in", " ", "202", "6"]);
        assert_eq!(pre_tokenize("x  42", 3), vec!["x", " ", " ", "42"]);
    }

    #[test]
    fn a_contraction_stays_whole() {
        assert_eq!(pre_tokenize("it's", 3), vec!["it", "'s"]);
    }

    /// Every path has to consume something, or encoding hangs on the first
    /// character it does not recognise.
    #[test]
    fn pre_tokenizing_always_terminates_and_loses_nothing() {
        for text in [
            "",
            " ",
            "   ",
            "\n\n",
            "a",
            "!",
            "  \n  x",
            "The capital of France is",
            "naïve café — 42 things",
        ] {
            let pieces = pre_tokenize(text, 3);
            assert_eq!(
                pieces.concat(),
                text,
                "the pieces of {text:?} should rejoin into it"
            );
        }
    }
}
