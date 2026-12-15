use mk_domain::split_page;
use mk_ports::{CharBox, ChunkId, DocId, PageText, Rect};

#[test]
fn sentence_boundaries_and_short_tails_are_deterministic() {
    let text = format!("{}。{}", "甲".repeat(399), "乙".repeat(120));
    let page = PageText {
        chars: text
            .chars()
            .enumerate()
            .map(|(offset, _)| CharBox {
                offset,
                loose_box: Rect {
                    x: 1.,
                    y: 2.,
                    width: 3.,
                    height: 4.,
                },
            })
            .collect(),
        text,
    };
    let doc = DocId("opaque".into());
    let chunks = split_page(&doc, [3; 32], 2, 7, &page);
    assert_eq!(chunks, split_page(&doc, [3; 32], 2, 7, &page));
    assert_eq!(
        chunks
            .iter()
            .map(|c| c.char_range.clone())
            .collect::<Vec<_>>(),
        [0..400, 352..520]
    );
    assert_eq!(chunks[1].id, ChunkId::from_document([3; 32], 1, 359));
    assert_eq!(chunks[0].page, 2);
    let text = "a".repeat(481);
    let page = PageText {
        chars: page.chars[..481].to_vec(),
        text,
    };
    assert_eq!(
        split_page(&doc, [3; 32], 0, 0, &page)
            .iter()
            .map(|c| c.char_range.clone())
            .collect::<Vec<_>>(),
        [0..465, 417..481]
    );
}

#[test]
fn compatibility_expansion_and_overlap_share_the_same_hard_budget() {
    let text = format!("{}𠀀中{}", "ﷺ".repeat(80), "ﷺ".repeat(55));
    let page = PageText {
        chars: text
            .chars()
            .enumerate()
            .map(|(offset, _)| CharBox {
                offset,
                loose_box: Rect {
                    x: 1.,
                    y: 2.,
                    width: 3.,
                    height: 4.,
                },
            })
            .collect(),
        text,
    };
    let doc = DocId("budget".into());
    let chunks = split_page(&doc, [4; 32], 1, 100, &page);
    let mut covered = 0;
    for chunk in &chunks {
        let measured: usize = chunk
            .text
            .chars()
            .map(|ch| if ch == 'ﷺ' { 18 } else { 1 })
            .sum();
        assert!(measured <= 499, "{measured}");
        assert!(chunk.char_range.start <= covered && chunk.char_range.end > covered);
        assert!(covered - chunk.char_range.start <= 48);
        covered = chunk.char_range.end;
        assert_eq!(
            chunk.id,
            ChunkId::from_document([4; 32], 1, 100 + chunk.char_range.start as u64)
        );
    }
    assert_eq!(covered, 137);
    assert_eq!(chunks, split_page(&doc, [4; 32], 1, 100, &page));
}

fn page_text(text: String) -> PageText {
    let chars = text
        .chars()
        .enumerate()
        .map(|(offset, _)| CharBox {
            offset,
            loose_box: Rect {
                x: 0.,
                y: 0.,
                width: 0.,
                height: 0.,
            },
        })
        .collect();
    PageText { text, chars }
}

#[test]
fn whitespace_only_page_produces_no_chunks() {
    let page = page_text(" \t\n\u{2003}".repeat(130));
    let doc = DocId("whitespace".into());
    assert!(split_page(&doc, [3; 32], 0, 0, &page).is_empty());
}

#[test]
fn skipping_whitespace_only_chunk_preserves_following_chunk() {
    let page = page_text(format!("{}{}", " ".repeat(480), "中".repeat(80)));
    let doc = DocId("mixed".into());
    let chunks = split_page(&doc, [3; 32], 2, 10, &page);
    assert_eq!(chunks.len(), 1);
    assert_eq!(chunks[0].char_range, 432..560);
    assert_eq!(chunks[0].id, ChunkId::from_document([3; 32], 1, 442));
    assert_eq!(
        chunks[0].text,
        format!("{}{}", " ".repeat(48), "中".repeat(80))
    );
}

#[test]
fn rotated_glyphs_form_lines_in_pdf_coordinates() {
    let mut text = page_text("甲乙\n丙丁".to_owned());
    for (i, x, y) in [(0, 20., 5.), (1, 20., 15.), (3, 40., 15.), (4, 40., 5.)] {
        text.chars[i].loose_box = Rect {
            x,
            y,
            width: 10.,
            height: 10.,
        };
    }
    let chunks = split_page(&DocId("page".into()), [1; 32], 0, 0, &text);
    assert_eq!(
        chunks[0].line_rects,
        [
            Rect {
                x: 20.,
                y: 5.,
                width: 10.,
                height: 20.
            },
            Rect {
                x: 40.,
                y: 5.,
                width: 10.,
                height: 20.
            }
        ]
    );
}
