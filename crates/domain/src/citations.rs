use crate::CitationSpan;

#[derive(Default)]
pub(crate) struct Parser {
    pub pending: String,
    offset: usize,
}

impl Parser {
    pub fn push(&mut self, delta: &str, count: usize, spans: &mut Vec<CitationSpan>) -> String {
        let mut text = String::new();
        for c in delta.chars() {
            if !self.pending.is_empty() {
                let square = self.pending.starts_with('[');
                if c.is_ascii_digit() || (square && matches!(c, ',' | ' ')) {
                    self.pending.push(c);
                    continue;
                }
                if let Some(numbers) = self.numbers(c, count) {
                    self.pending.clear();
                    for index in numbers {
                        let start = self.offset;
                        let marker = format!("[{index}]");
                        self.offset += marker.chars().count();
                        spans.push(CitationSpan {
                            range: start..self.offset,
                            index,
                        });
                        text.push_str(&marker);
                    }
                    continue;
                }
                self.offset += self.pending.chars().count();
                text.push_str(&self.pending);
                self.pending.clear();
            }
            if matches!(c, '[' | '【') {
                self.pending.push(c);
            } else {
                self.offset += 1;
                text.push(c);
            }
        }
        text
    }

    fn numbers(&self, close: char, count: usize) -> Option<Vec<i32>> {
        let body = match close {
            ']' => self.pending.strip_prefix('[')?,
            '】' => self.pending.strip_prefix('【')?,
            _ => return None,
        };
        if body.trim() != body {
            return None;
        }
        body.split(',')
            .map(|part| {
                part.trim()
                    .parse::<i32>()
                    .ok()
                    .filter(|&n| (1..=count as i32).contains(&n))
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_scalar_split_yields_the_same_text_and_offsets() {
        for (raw, expected, marks) in [
            ("[1]", "[1]", vec![(0, 1)]),
            ("[1, 2]", "[1][2]", vec![(0, 1), (3, 2)]),
            ("[1][2]", "[1][2]", vec![(0, 1), (3, 2)]),
            ("【1】", "[1]", vec![(0, 1)]),
            ("[1]和【1】", "[1]和[1]", vec![(0, 1), (4, 1)]),
            ("[0] [3] 【9】 [x]", "[0] [3] 【9】 [x]", vec![]),
            ("[1, 9]", "[1, 9]", vec![]),
            ("🧭据[1, 2]。", "🧭据[1][2]。", vec![(2, 1), (5, 2)]),
            (
                "[ 1] [1 ] [1 , 2]",
                "[ 1] [1 ] [1][2]",
                vec![(10, 1), (13, 2)],
            ),
            ("结论【1", "结论【1", vec![]),
            (
                "[x[2] [1,] [1 2] 【1,2】",
                "[x[2] [1,] [1 2] 【1,2】",
                vec![(2, 2)],
            ),
        ] {
            for (i, _) in raw.char_indices().chain([(raw.len(), ' ')]) {
                let mut parser = Parser::default();
                let mut spans = vec![];
                let mut answer = parser.push(&raw[..i], 2, &mut spans);
                answer.push_str(&parser.push(&raw[i..], 2, &mut spans));
                answer.push_str(&parser.pending);
                assert_eq!(answer, expected, "split at {i} in {raw}");
                assert_eq!(
                    spans,
                    marks
                        .iter()
                        .map(|&(start, index)| CitationSpan {
                            range: start..start + 3,
                            index
                        })
                        .collect::<Vec<_>>()
                );
            }
        }
    }
}
