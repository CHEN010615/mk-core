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
