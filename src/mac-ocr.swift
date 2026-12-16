// The macOS reader behind `ocr(bytes)`: Apple Vision, and LiveText when it works. macOS only.
//
// Adapted from the mining node's helper (elephant-xyz/mining-node#7, src/mac-ocr.swift) so that
// `ocr()` reads documents the way the node did and the mortgage package's rules see the same text.
// build.rs compiles it with swiftc and the binary embeds it (src/ocr.rs writes it out on first use).
//
// Usage:
//   mac-ocr --count <file>
//     Prints the number of pages: a PDF's pages, an image's frames (a TIFF may hold several).
//   mac-ocr --pages 1,2,3 [--engines vision,livetext] <file>
//     Prints {"pages":[{"vision":"...","livetext":"..."}],"livetext":true|false}, one entry per
//     page asked for, each engine's text in reading order: words grouped into rows by their
//     vertical centre, rows read top to bottom and each left to right (the package's orderPage).
//
// Vision is the public VNRecognizeTextRequest (accurate, en-US). LiveText is the private
// VKCImageAnalyzer, called as the ocrmac Python package calls it. A private class can change with
// a macOS update, so a LiveText failure is reported as "livetext": false and Vision carries on.
// A page is rendered at 300 dpi, or smaller so that its long side is at most 3300 pixels.
import AppKit
import Foundation
import ImageIO
import ObjectiveC
import PDFKit
import Vision
import VisionKit

typealias Box = (text: String, left: Double, top: Double, height: Double)

func fail(_ message: String) -> Never {
  FileHandle.standardError.write((message + "\n").data(using: .utf8)!)
  exit(2)
}

// MARK: - Input

let maxSide = 3300.0

func pdfPages(_ url: URL) -> PDFDocument? {
  return PDFDocument(url: url)
}

func render(_ page: PDFPage) -> CGImage {
  let box = page.bounds(for: .mediaBox)
  let scale = min(300.0 / 72.0, maxSide / max(box.width, box.height, 1))
  let width = max(Int((box.width * scale).rounded()), 1)
  let height = max(Int((box.height * scale).rounded()), 1)
  guard
    let ctx = CGContext(
      data: nil, width: width, height: height, bitsPerComponent: 8, bytesPerRow: 0,
      space: CGColorSpaceCreateDeviceRGB(), bitmapInfo: CGImageAlphaInfo.noneSkipLast.rawValue)
  else { fail("mac-ocr: cannot allocate a page of \(width)x\(height)") }
  ctx.setFillColor(CGColor(red: 1, green: 1, blue: 1, alpha: 1))
  ctx.fill(CGRect(x: 0, y: 0, width: width, height: height))
  ctx.scaleBy(x: scale, y: scale)
  ctx.translateBy(x: -box.minX, y: -box.minY)
  page.draw(with: .mediaBox, to: ctx)
  guard let image = ctx.makeImage() else { fail("mac-ocr: cannot render a page") }
  return image
}

func frames(_ url: URL) -> CGImageSource {
  guard let source = CGImageSourceCreateWithURL(url as CFURL, nil), CGImageSourceGetCount(source) > 0
  else { fail("mac-ocr: cannot read the image") }
  return source
}

/// The pages asked for, rendered, in order.
func images(_ url: URL, isPDF: Bool, pages: [Int]) -> [CGImage] {
  if isPDF {
    guard let doc = pdfPages(url) else { fail("mac-ocr: cannot open the PDF") }
    return pages.map { n in
      guard let page = doc.page(at: n - 1) else { fail("mac-ocr: the PDF has no page \(n)") }
      return render(page)
    }
  }
  let source = frames(url)
  return pages.map { n in
    guard let image = CGImageSourceCreateImageAtIndex(source, n - 1, nil) else {
      fail("mac-ocr: the image has no frame \(n)")
    }
    return image
  }
}

// MARK: - Reading order (the mortgage package's orderPage)

func order(_ boxes: [Box]) -> String {
  if boxes.isEmpty { return "" }
  let heights = boxes.map { $0.height }.sorted()
  let tolerance = heights[heights.count / 2] * 0.45
  let centre = { (box: Box) in box.top + box.height / 2 }
  var rows: [(centre: Double, boxes: [Box])] = []
  for box in boxes.sorted(by: { centre($0) < centre($1) }) {
    if let last = rows.last, abs(centre(box) - last.centre) <= tolerance {
      let joined = last.boxes + [box]
      rows[rows.count - 1] = (joined.map(centre).reduce(0, +) / Double(joined.count), joined)
    } else {
      rows.append((centre(box), [box]))
    }
  }
  return rows.map { row in row.boxes.sorted { $0.left < $1.left }.map { $0.text }.joined(separator: " ") }
    .joined(separator: "\n")
}

// MARK: - Vision

// A line Vision read, in fractions of the image, top-left origin.
typealias Line = (text: String, left: Double, right: Double, top: Double, bottom: Double)

func recognise(_ image: CGImage) -> [Line] {
  let request = VNRecognizeTextRequest()
  request.recognitionLevel = .accurate
  request.recognitionLanguages = ["en-US"]
  do {
    try VNImageRequestHandler(cgImage: image, options: [:]).perform([request])
  } catch { return [] }
  return (request.results ?? []).compactMap { observation in
    guard let text = observation.topCandidates(1).first?.string else { return nil }
    let b = observation.boundingBox  // bottom-left origin
    return (text, Double(b.minX), Double(b.maxX), Double(1 - b.maxY), Double(1 - b.minY))
  }
}

// Vision on a whole page can merge or leave out a block of dense text that it reads exactly in
// a smaller crop: on the standard 3010 mortgage it often loses paragraph (E), with the loan
// amount and the maturity date. Which block it loses depends on the crop, so each page is read
// twice: whole, and in 2 horizontal strips. In the strip reading each line is kept from the one
// strip whose half of the page holds its centre (the strips overlap by more than a line, so a
// line cut by one strip's edge is read whole by the other). The reading with more text is the
// page's, and a line the other reading found where it has none (no overlapping line) is added.
// This doubles Vision's time per page.
let tilings = [1, 2]
let overlap = 0.04

func strips(_ image: CGImage, _ count: Int) -> [Line] {
  let height = Double(image.height)
  var lines: [Line] = []
  for k in 0..<count {
    let low = Double(k) / Double(count)
    let high = Double(k + 1) / Double(count)
    let top = max(Int(((low - overlap) * height).rounded()), 0)
    let bottom = min(Int(((high + overlap) * height).rounded()), image.height)
    guard let crop = image.cropping(to: CGRect(x: 0, y: top, width: image.width, height: bottom - top))
    else { continue }
    let scale = Double(bottom - top) / height
    let offset = Double(top) / height
    for line in recognise(crop) {
      let placed: Line = (
        line.text, line.left, line.right, offset + line.top * scale, offset + line.bottom * scale
      )
      let centre = (placed.top + placed.bottom) / 2
      if centre >= low && (centre < high || k == count - 1) { lines.append(placed) }
    }
  }
  return lines
}

func vision(_ image: CGImage) -> [Box] {
  let size = { (lines: [Line]) in lines.reduce(0) { $0 + $1.text.count } }
  let readings = tilings.map { strips(image, $0) }.sorted { size($0) > size($1) }
  guard let base = readings.first else { return [] }
  var lines = base
  for reading in readings.dropFirst() {
    for line in reading {
      let known = lines.contains { old in
        min(old.bottom, line.bottom) - max(old.top, line.top) > 0
          && min(old.right, line.right) > max(old.left, line.left)
      }
      if !known { lines.append(line) }
    }
  }
  return lines.map { ($0.text, $0.left, $0.top, $0.bottom - $0.top) }
}

// MARK: - LiveText (private VKCImageAnalyzer, as ocrmac calls it)

typealias InitWithImage = @convention(c) (AnyObject, Selector, AnyObject, Int) -> AnyObject
typealias ProgressBlock = @convention(block) (Double) -> Void
typealias DoneBlock = @convention(block) (AnyObject?, AnyObject?) -> Void
typealias Process = @convention(c) (AnyObject, Selector, AnyObject, ProgressBlock, DoneBlock) -> Void
typealias RectGetter = @convention(c) (AnyObject, Selector) -> CGRect

func call(_ object: AnyObject, _ name: String) -> AnyObject? {
  let selector = NSSelectorFromString(name)
  guard object.responds(to: selector) else { return nil }
  return object.perform(selector)?.takeUnretainedValue()
}

func rect(_ object: AnyObject, _ name: String) -> CGRect? {
  let selector = NSSelectorFromString(name)
  guard object.responds(to: selector), let imp = (object as? NSObject)?.method(for: selector)
  else { return nil }
  return unsafeBitCast(imp, to: RectGetter.self)(object, selector)
}

// VKCImageAnalyzer lives in a framework the linker drops when no public symbol is used,
// so load it explicitly.
let liveTextLoaded: Bool = {
  for path in [
    "/System/Library/Frameworks/VisionKit.framework/VisionKit",
    "/System/Library/PrivateFrameworks/VisionKitCore.framework/VisionKitCore",
  ] {
    _ = dlopen(path, RTLD_NOW)
  }
  return NSClassFromString("VKCImageAnalyzer") != nil
}()

func livetext(_ image: CGImage) -> [Box]? {
  guard liveTextLoaded, let analyzerClass = NSClassFromString("VKCImageAnalyzer") as? NSObject.Type,
    let requestClass = NSClassFromString("VKCImageAnalyzerRequest") as? NSObject.Type
  else { return nil }
  let nsImage = NSImage(cgImage: image, size: NSSize(width: image.width, height: image.height))
  let analyzer = analyzerClass.init()
  let initSelector = NSSelectorFromString("initWithImage:requestType:")
  guard let blank = call(requestClass, "alloc") as? NSObject, blank.responds(to: initSelector)
  else { return nil }
  let initImp = blank.method(for: initSelector)
  let request = unsafeBitCast(initImp, to: InitWithImage.self)(blank, initSelector, nsImage, 1)
  _ = (request as? NSObject)?.perform(NSSelectorFromString("setLocales:"), with: ["en-US"])

  var boxes: [Box]? = nil
  var done = false
  let progress: ProgressBlock = { _ in }
  let completion: DoneBlock = { analysis, error in
    defer {
      done = true
      CFRunLoopStop(CFRunLoopGetMain())
    }
    guard error == nil, let analysis, let lines = call(analysis, "allLines") as? [AnyObject]
    else { return }
    var out: [Box] = []
    for line in lines {
      for token in (call(line, "children") as? [AnyObject]) ?? [] {
        guard let text = call(token, "string") as? String, let quad = call(token, "quad"),
          let b = rect(quad, "boundingBox")
        else { continue }
        out.append((text, Double(b.minX), Double(b.minY), Double(b.height)))  // top-left origin
      }
    }
    boxes = out
  }
  let processSelector = NSSelectorFromString("processRequest:progressHandler:completionHandler:")
  guard analyzer.responds(to: processSelector) else { return nil }
  let processImp = analyzer.method(for: processSelector)
  unsafeBitCast(processImp, to: Process.self)(analyzer, processSelector, request, progress, completion)
  let deadline = Date().addingTimeInterval(60)
  while !done && Date() < deadline {
    _ = CFRunLoopRunInMode(.defaultMode, 1.0, false)
  }
  return boxes
}

// MARK: - Main

var count = false
var pages: [Int] = []
var engines: Set<String> = ["vision", "livetext"]
var files: [URL] = []
var args = CommandLine.arguments.dropFirst().makeIterator()
while let arg = args.next() {
  switch arg {
  case "--count":
    count = true
  case "--pages":
    guard let value = args.next() else { fail("--pages needs a value") }
    pages = value.split(separator: ",").compactMap { Int($0) }
  case "--engines":
    guard let value = args.next() else { fail("--engines needs a value") }
    engines = Set(value.split(separator: ",").map(String.init))
  default:
    files.append(URL(fileURLWithPath: arg))
  }
}
guard files.count == 1, let file = files.first else {
  fail("usage: mac-ocr --count <file> | mac-ocr --pages 1,2 [--engines vision,livetext] <file>")
}
let isPDF = (try? FileHandle(forReadingFrom: file).read(upToCount: 5)) == "%PDF-".data(using: .ascii)

if count {
  let total =
    isPDF
    ? (pdfPages(file) ?? { fail("mac-ocr: cannot open the PDF") }()).pageCount
    : CGImageSourceGetCount(frames(file))
  print(total)
  exit(0)
}
if pages.isEmpty { fail("mac-ocr: --pages names no page") }
let read = images(file, isPDF: isPDF, pages: pages)

// Vision runs on background threads, every page at once, while LiveText (which needs the main
// run loop) reads the pages in turn on the main thread: a batch costs about the slower engine,
// not the sum. Once LiveText fails on a page it is not tried again, and "livetext" is false.
final class Slots<T> {
  private var items: [T?]
  private let lock = NSLock()
  init(_ count: Int) { items = Array(repeating: nil, count: count) }
  subscript(i: Int) -> T? {
    get {
      lock.lock()
      defer { lock.unlock() }
      return items[i]
    }
    set {
      lock.lock()
      items[i] = newValue
      lock.unlock()
    }
  }
}
let visionPages = Slots<[Box]>(read.count)
let visionDone = DispatchGroup()
if engines.contains("vision") {
  for (i, image) in read.enumerated() {
    DispatchQueue.global(qos: .userInitiated).async(group: visionDone) {
      visionPages[i] = vision(image)
    }
  }
}
var liveOK = engines.contains("livetext")
var livePages: [[Box]?] = Array(repeating: nil, count: read.count)
if liveOK {
  for (i, image) in read.enumerated() {
    guard let boxes = livetext(image) else {
      liveOK = false
      break
    }
    livePages[i] = boxes
  }
}
visionDone.wait()
var result: [[String: String]] = []
for i in read.indices {
  var page: [String: String] = [:]
  if engines.contains("vision") { page["vision"] = order(visionPages[i] ?? []) }
  if liveOK, let boxes = livePages[i] { page["livetext"] = order(boxes) }
  result.append(page)
}
let json = try JSONSerialization.data(withJSONObject: ["pages": result, "livetext": liveOK])
FileHandle.standardOutput.write(json)
