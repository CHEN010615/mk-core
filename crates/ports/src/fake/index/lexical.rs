use std::collections::BTreeSet;
use std::ops::Range;

use unicode_normalization::char::{
    canonical_combining_class, decompose_canonical, decompose_compatible, is_combining_mark,
};
use unicode_normalization::UnicodeNormalization;
use unicode_script::{Script, UnicodeScript};

pub(super) struct LexicalText(Vec<Token>);

struct Token {
    cjk: bool,
    text: Vec<char>,
    sources: Vec<Range<usize>>,
}

#[derive(PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct QueryTerm {
    cjk: bool,
    text: Vec<char>,
}

impl LexicalText {
    pub(super) fn new(text: &str) -> Self {
        let mut tokens: Vec<Token> = Vec::new();
        let mut current: Option<usize> = None;
        for (ch, source) in normalize(text) {
            if is_combining_mark(ch) {
                if let Some(token) = current {
                    let token = &mut tokens[token];
                    token.text.push(ch);
                    token.sources.push(source);
                }
                continue;
            }
            if !ch.is_alphanumeric() {
                current = None;
                continue;
            }

            let cjk = ch.script_extension().iter().any(|script| {
                matches!(
                    script,
                    Script::Han | Script::Hiragana | Script::Katakana | Script::Hangul
                )
            });
            if let Some(index) = current.filter(|&index| tokens[index].cjk == cjk) {
                tokens[index].text.push(ch);
                tokens[index].sources.push(source);
            } else {
                current = Some(tokens.len());
                tokens.push(Token {
                    cjk,
                    text: vec![ch],
                    sources: vec![source],
                });
            }
        }
        Self(tokens)
    }

    pub(super) fn query(text: &str) -> BTreeSet<QueryTerm> {
        let mut terms = BTreeSet::new();
        for Token { cjk, text, .. } in Self::new(text).0 {
            if cjk && text.len() >= 3 {
                terms.extend(text.windows(3).map(|trigram| QueryTerm {
                    cjk,
                    text: trigram.to_vec(),
                }));
            } else {
                terms.insert(QueryTerm { cjk, text });
            }
        }
        terms
    }

    pub(super) fn score(&self, terms: &BTreeSet<QueryTerm>) -> Option<(f32, Vec<Range<usize>>)> {
        let mut ranges = Vec::new();
        let mut matched_terms = 0;
        for term in terms {
            let count_before = ranges.len();
            for token in self.0.iter().filter(|token| token.cjk == term.cjk) {
                let width = term.text.len();
                if !term.cjk && token.text.len() != width {
                    continue;
                }
                for (start, word) in token.text.windows(width).enumerate() {
                    if word == term.text {
                        let sources = &token.sources[start..start + width];
                        ranges.push(sources.iter().fold(sources[0].clone(), |range, next| {
                            range.start.min(next.start)..range.end.max(next.end)
                        }));
                    }
                }
            }
            matched_terms += usize::from(ranges.len() != count_before);
        }
        if matched_terms == 0 {
            return None;
        }

        ranges.sort_unstable_by_key(|range| range.start);
        let mut merged: Vec<Range<usize>> = Vec::new();
        for range in ranges {
            match merged.last_mut() {
                Some(previous) if range.start <= previous.end => {
                    previous.end = previous.end.max(range.end);
                }
                _ => merged.push(range),
            }
        }
        Some((matched_terms as f32, merged))
    }
}

fn decomposition_offsets(text: &str, compatibility: bool) -> impl Iterator<Item = usize> {
    let mut scalars = Vec::new();
    for (offset, ch) in text.chars().enumerate() {
        let add = |part| scalars.push((canonical_combining_class(part), offset));
        if compatibility {
            decompose_compatible(ch, add);
        } else {
            decompose_canonical(ch, add);
        }
    }
    // Canonical order reorders marks within each run and preserves ties.
    for run in scalars.chunk_by_mut(|left, right| left.0 != 0 && right.0 != 0) {
        run.sort_by_key(|&(class, _)| class);
    }
    scalars.into_iter().map(|(_, offset)| offset)
}

fn normalize(text: &str) -> Vec<(char, Range<usize>)> {
    let normalized: String = text.nfkc().collect();
    let mut sources = vec![None; normalized.chars().count()];
    // NFKD(original) and NFD(normalized) have identical scalars in canonical order.
    // Align their offsets to retain provenance through both expansion and composition.
    for (source, target) in
        decomposition_offsets(text, true).zip(decomposition_offsets(&normalized, false))
    {
        let range = sources[target].get_or_insert(source..source + 1);
        range.start = range.start.min(source);
        range.end = range.end.max(source + 1);
    }

    // Whole-string lowercase retains the correct contextual form of Greek sigma.
    // Context changes its shape, while the per-scalar length determines its provenance.
    let lowered = normalized.to_lowercase();
    let offsets = normalized.chars().zip(sources).flat_map(|(ch, source)| {
        let source = source.expect("each normalized scalar has a source");
        ch.to_lowercase().map(move |_| source.clone())
    });
    lowered.chars().zip(offsets).collect()
}
