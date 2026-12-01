import Foundation
import PDFKit

struct Passage: Decodable {
    let text: String
    let location: Location
}

struct Location: Decodable {
    let page: Int
    let rects: [Rect]
}

struct Rect: Decodable {
    let x: Double
    let y: Double
    let width: Double
    let height: Double
}

func withoutWhitespace(_ text: String) -> String {
    text.filter { !$0.isWhitespace }
}

let directory = URL(fileURLWithPath: #filePath).deletingLastPathComponent()
let passages = try JSONDecoder().decode(
    [Passage].self, from: Data(contentsOf: directory.appendingPathComponent("passages.json"))
)
precondition(passages.count == 10, "Expected one passage per sample page")
guard let document = PDFDocument(url: directory.appendingPathComponent("sample.pdf")) else {
    fatalError("PDFKit could not open sample.pdf")
}
var matched = 0
for passage in passages {
    guard let page = document.page(at: passage.location.page) else {
        fatalError("Missing PDF page \(passage.location.page + 1)")
    }
    let origin = page.bounds(for: .mediaBox).origin
    let selected = passage.location.rects.map { rect in
        let bounds = CGRect(
            x: origin.x + rect.x, y: origin.y + rect.y,
            width: rect.width, height: rect.height
        )
        guard let text = page.selection(for: bounds)?.string else {
            fatalError("No selectable text in \(bounds) on page \(passage.location.page + 1)")
        }
        return text
    }.joined()
    if withoutWhitespace(selected) == withoutWhitespace(passage.text) {
        matched += 1
    } else {
        print("Page \(passage.location.page + 1) differs: \(selected)")
    }
}
print("PDFKit matched \(matched)/\(passages.count) passages")
if matched != passages.count {
    exit(1)
}
