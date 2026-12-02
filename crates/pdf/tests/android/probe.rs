use std::{hint::black_box, sync::Arc};

use mk_ports::fake::FakeByteSource;
use mk_ports::{CancelToken, PdfExtractor};

// Both builds expose the same symbol and retain the extractor's three operations.
// The probe is linked and inspected by CI.
#[no_mangle]
pub extern "C" fn pdf_probe_extract() -> usize {
    let bytes = black_box(include_bytes!("text.pdf"));
    let doc = extractor()
        .open(Arc::new(FakeByteSource::new(bytes.to_vec())))
        .expect("probe PDF opens");
    let geometry = doc.page_geometry(0).expect("probe PDF has a first page");
    let page = doc
        .extract_page(0, &CancelToken::new())
        .expect("probe PDF contains text");
    black_box((doc.page_count(), geometry, page.chars));
    page.text.len()
}

#[cfg(feature = "real-pdf")]
fn extractor() -> impl PdfExtractor {
    mk_pdf::PdfiumExtractor
}

#[cfg(not(feature = "real-pdf"))]
fn extractor() -> impl PdfExtractor {
    use mk_ports::fake::{FakePage, FakePdf, FakePdfExtractor};
    use mk_ports::{CharBox, PageGeometry, PageText, Rect};

    let bounds = Rect {
        x: 0.0,
        y: 0.0,
        width: 10.0,
        height: 10.0,
    };
    FakePdfExtractor::new(FakePdf::Pages(vec![FakePage {
        geometry: PageGeometry {
            media_box: bounds,
            crop_box: bounds,
            rotation: 0,
        },
        text: PageText {
            text: "x".to_owned(),
            chars: vec![CharBox {
                offset: 0,
                loose_box: bounds,
            }],
        },
    }]))
}
