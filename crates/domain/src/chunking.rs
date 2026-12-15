use mk_ports::{Chunk, ChunkId, DocId, PageText, Rect};
use unicode_normalization::char::decompose_compatible;

pub const CHUNKER_VERSION: u32 = 1;

// For the verified GGUFs with llama.cpp b12925, E5 normalization is bounded
// by this NFKD cost plus one dummy marker. Verify again with the final B5 GGUF.
const MAX_COMPATIBLE_SCALARS: usize = 499;

struct Chunking {
    max_scalars: usize,
    overlap: usize,
    tail_target: usize,
    boundary_window: usize,
}

const M1: Chunking = Chunking {
    max_scalars: 480,
    overlap: 48,
    tail_target: 64,
    boundary_window: 96,
};

/// Splits the original extracted text without changing its scalar offsets.
pub fn split_page(
    doc: &DocId,
    digest: [u8; 32],
    page: u32,
    document_offset: u64,
    text: &PageText,
) -> Vec<Chunk> {
    let scalars: Vec<_> = text.text.char_indices().collect();
    let total = scalars.len();
    let mut costs = Vec::with_capacity(total + 1);
    costs.push(0);
    for &(_, ch) in &scalars {
        let mut cost = costs[costs.len() - 1];
        decompose_compatible(ch, |_| cost += 1);
        costs.push(cost);
    }
    let mut chunks = Vec::new();
    let mut start = 0;
    let mut covered = 0;
    while start < total {
        let scalar_limit = total.min(start + M1.max_scalars);
        let limit = start
            + costs[start..=scalar_limit]
                .partition_point(|&cost| cost - costs[start] <= MAX_COMPATIBLE_SCALARS)
            - 1;
        let end = if limit == total {
            total
        } else {
            let min_new_tail = M1.tail_target - M1.overlap;
            let upper = if limit == scalar_limit {
                limit.min(total - min_new_tail).max(covered + 1)
            } else {
                limit
            };
            let lower = limit.saturating_sub(M1.boundary_window).max(covered + 1);
            (lower..=upper)
                .rev()
                .find(|&i| sentence_end(&scalars, i))
                .or_else(|| {
                    (lower..=upper).rev().find(|&i| {
                        scalars[i - 1].1.is_whitespace()
                            && (scalars[i - 1].1 != '\r' || scalars[i].1 != '\n')
                    })
                })
                .unwrap_or(upper)
        };
        let byte_start = scalars[start].0;
        let byte_end = if end < total {
            scalars[end].0
        } else {
            text.text.len()
        };
        let chunk_text = &text.text[byte_start..byte_end];
        if !chunk_text.trim().is_empty() {
            chunks.push(Chunk {
                id: ChunkId::from_document(digest, CHUNKER_VERSION, document_offset + start as u64),
                doc_id: doc.clone(),
                page,
                char_range: start..end,
                text: chunk_text.to_owned(),
                line_rects: line_rects(text, &scalars, start, end),
            });
        }
        if end == total {
            break;
        }
        covered = end;
        let overlap_start = end.saturating_sub(M1.overlap).max(start + 1);
        // Budget the overlap as well so dense text still makes useful forward progress.
        start = overlap_start
            + costs[overlap_start..end].partition_point(|&cost| costs[end] - cost > M1.overlap);
    }
    chunks
}

fn sentence_end(scalars: &[(usize, char)], index: usize) -> bool {
    let last = scalars[index - 1].1;
    let next = scalars[index].1;
    let closing = |ch| matches!(ch, '"' | '\'' | '”' | '’' | '」' | '』' | '）' | ')');
    let terminal = |ch| matches!(ch, '。' | '！' | '？' | '!' | '?');
    if terminal(next) || closing(next) {
        return false;
    }
    let mark = if closing(last) {
        scalars[..index]
            .iter()
            .rev()
            .find(|(_, ch)| !closing(*ch))
            .map(|(_, ch)| *ch)
    } else {
        Some(last)
    };
    mark.is_some_and(|ch| terminal(ch) || (ch == '.' && next.is_whitespace()))
}

fn same_line(line: Rect, glyph: Rect) -> bool {
    if glyph.y < line.y + line.height && line.y < glyph.y + glyph.height {
        return true;
    }
    // Text counter-rotated on a 90° or 270° page advances along PDF y.
    // Contiguous loose boxes share an edge, modulo f32 PDF coordinates.
    const EDGE: f32 = 0.001;
    (glyph.x - line.x).abs() <= EDGE
        && ((glyph.y - (line.y + line.height)).abs() <= EDGE
            || (line.y - (glyph.y + glyph.height)).abs() <= EDGE)
}

fn line_rects(text: &PageText, scalars: &[(usize, char)], start: usize, end: usize) -> Vec<Rect> {
    let no_glyph = Rect {
        x: 0.,
        y: 0.,
        width: 0.,
        height: 0.,
    };
    let mut lines = Vec::new();
    let mut current: Option<Rect> = None;
    for ((_, ch), glyph) in scalars[start..end].iter().zip(&text.chars[start..end]) {
        if matches!(ch, '\r' | '\n') {
            lines.extend(current.take());
        }
        let rect = glyph.loose_box;
        if rect == no_glyph {
            continue;
        }
        current = Some(match current {
            Some(line) if same_line(line, rect) => {
                let x = line.x.min(rect.x);
                let y = line.y.min(rect.y);
                Rect {
                    x,
                    y,
                    width: (line.x + line.width).max(rect.x + rect.width) - x,
                    height: (line.y + line.height).max(rect.y + rect.height) - y,
                }
            }
            previous => {
                lines.extend(previous);
                rect
            }
        });
    }
    lines.extend(current);
    lines
}
