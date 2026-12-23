// The macOS reader behind `ocr(bytes)`: Apple Vision, and LiveText when it works. Apple silicon Macs only.
//
// Adapted from the mining node's helper (elephant-xyz/mining-node#7, src/mac-ocr.swift) so that
// `ocr()` reads documents the way the node did and the mortgage package's rules see the same text.
// build.rs compiles it with swiftc and the binary embeds it (src/ocr.rs writes it out on first use).
//
// Usage:
//   mac-ocr [--timeout-ms <ms>] --count <file>
//     Prints the number of pages: a PDF's pages, an image's frames (a TIFF may hold several).
//   mac-ocr [--timeout-ms <ms>] --pages 1,2,3 <file>
//     Prints {"pages":[{"vision":"...","livetext":"..."}],"livetext":true|false}, one entry per
//     page asked for, each engine's text in reading order: words grouped into rows by their
//     vertical centre, rows read top to bottom and each left to right (the package's orderPage).
//
// Vision is the public VNRecognizeTextRequest (accurate, en-US). LiveText is the private
// VKCImageAnalyzer, called as the ocrmac Python package calls it. A private class can change with
// a macOS update, so a LiveText failure is reported as "livetext": false and Vision carries on.
// A page is rendered at 300 dpi, or smaller so that its long side is at most 3300 pixels.
import AppKit
import Darwin
import Dispatch
import Foundation
import ImageIO
import ObjectiveC
import PDFKit
import Vision
import VisionKit

typealias Box = (text: String, left: Double, top: Double, height: Double)

func writeStderr(_ message: String) {
  let bytes = Array(message.utf8)
  bytes.withUnsafeBytes { buf in
    if let base = buf.baseAddress {
      _ = Darwin.write(STDERR_FILENO, base, buf.count)
    }
  }
}

func fail(_ message: String) -> Never {
  writeStderr(message + "\n")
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

// Vision on a whole page can merge or leave out a block of dense text that it reads exactly in
// a smaller crop: on the standard 3010 mortgage it often loses paragraph (E), with the loan
// amount and the maturity date. So a page is read in two halves, top and bottom, each reaching 4%
// of the page past the middle. The top half keeps the lines whose centre is above the middle.
// Vision measures a line a little differently in each half, so the bottom half keeps the lines
// whose centre is below 2% above the middle, unless a line the top half kept holds that centre: a
// line at the middle is neither lost nor read twice. An image under 1000 pixels tall is read
// whole, since 2% of it can be less than half a line.
let overlap = 0.04

func vision(_ image: CGImage) -> [Box] {
  let height = Double(image.height)
  let halves = image.height < 1000 ? 1 : 2
  var boxes: [Box] = []
  var kept: [CGRect] = []
  for half in 0..<halves {
    let low = Double(half) / Double(halves)
    let high = Double(half + 1) / Double(halves)
    let top = max(Int(((low - overlap) * height).rounded()), 0)
    let bottom = min(Int(((high + overlap) * height).rounded()), image.height)
    guard let crop = image.cropping(to: CGRect(x: 0, y: top, width: image.width, height: bottom - top))
    else { return [] }
    let scale = Double(bottom - top) / height
    let offset = Double(top) / height
    let request = VNRecognizeTextRequest()
    request.recognitionLevel = .accurate
    request.recognitionLanguages = ["en-US"]
    do {
      try VNImageRequestHandler(cgImage: crop, options: [:]).perform([request])
    } catch { return [] }
    for observation in request.results ?? [] {
      guard let text = observation.topCandidates(1).first?.string else { continue }
      let b = observation.boundingBox  // bottom-left origin, in the half
      let line = CGRect(x: b.minX, y: offset + (1 - b.maxY) * scale, width: b.width, height: b.height * scale)
      if line.midY >= high { continue }
      if line.midY < low - overlap / 2 || kept.contains(where: { $0.contains(CGPoint(x: line.midX, y: line.midY)) }) {
        continue
      }
      if half == 0 { kept.append(line) }
      boxes.append((text, line.minX, line.minY, line.height))
    }
  }
  return boxes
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

func livetext(_ image: CGImage, deadline overallDeadline: Date) -> [Box]? {
  if Date() >= overallDeadline { return nil }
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
  let deadline = min(Date().addingTimeInterval(60), overallDeadline)
  while !done && Date() < deadline {
    let step = min(1.0, max(0.01, deadline.timeIntervalSinceNow))
    _ = CFRunLoopRunInMode(.defaultMode, step, false)
  }
  return boxes
}

// MARK: - Watchdogs

func installParentWatchdog() -> DispatchSourceProcess? {
  let parentPid = getppid()
  guard parentPid > 1 else { return nil }
  let source = DispatchSource.makeProcessSource(
    identifier: parentPid, eventMask: .exit, queue: DispatchQueue.global(qos: .utility))
  source.setEventHandler {
    _exit(1)
  }
  source.resume()
  if getppid() != parentPid {
    _exit(1)
  }
  return source
}

func installStdinPipeWatchdog() {
  var st = stat()
  guard fstat(STDIN_FILENO, &st) == 0, (st.st_mode & S_IFMT) == S_IFIFO else { return }
  let thread = Thread {
    var buf = [UInt8](repeating: 0, count: 64)
    while true {
      let n = Darwin.read(STDIN_FILENO, &buf, buf.count)
      if n > 0 { continue }
      if n == -1 && errno == EINTR { continue }
      _exit(1)
    }
  }
  thread.name = "mac-ocr-stdin-watchdog"
  thread.start()
}

// MARK: - Main

let parentWatchdog = installParentWatchdog()
installStdinPipeWatchdog()

var count = false
var pages: [Int] = []
var files: [URL] = []
var timeoutMs = 300_000
var args = CommandLine.arguments.dropFirst().makeIterator()
while let arg = args.next() {
  switch arg {
  case "--count":
    count = true
  case "--pages":
    guard let value = args.next() else { fail("--pages needs a value") }
    pages = value.split(separator: ",").compactMap { Int($0) }
  case "--timeout-ms":
    guard let value = args.next(), let parsed = Int(value), parsed > 0 else {
      fail("mac-ocr: --timeout-ms needs a positive integer")
    }
    timeoutMs = parsed
  default:
    files.append(URL(fileURLWithPath: arg))
  }
}
guard files.count == 1, let file = files.first else {
  fail("usage: mac-ocr [--timeout-ms <ms>] --count <file> | mac-ocr [--timeout-ms <ms>] --pages 1,2 <file>")
}

let effectiveTimeoutMs = timeoutMs
let dispatchDeadline = DispatchTime.now() + .milliseconds(min(effectiveTimeoutMs, 86_400_000))
let overallDeadline = Date().addingTimeInterval(Double(effectiveTimeoutMs) / 1000.0)
DispatchQueue.global(qos: .utility).asyncAfter(deadline: dispatchDeadline) {
  writeStderr("mac-ocr: timed out after \(effectiveTimeoutMs)ms\n")
  _exit(124)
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
for (i, image) in read.enumerated() {
  DispatchQueue.global(qos: .userInitiated).async(group: visionDone) {
    visionPages[i] = vision(image)
  }
}
var livePages: [[Box]] = []
for image in read {
  guard let boxes = livetext(image, deadline: overallDeadline) else { break }
  livePages.append(boxes)
}
let liveOK = livePages.count == read.count
if visionDone.wait(timeout: dispatchDeadline) == .timedOut {
  writeStderr("mac-ocr: timed out after \(effectiveTimeoutMs)ms\n")
  _exit(124)
}
withExtendedLifetime(parentWatchdog) {}
var result: [[String: String]] = []
for i in read.indices {
  var page = ["vision": order(visionPages[i] ?? [])]
  if liveOK { page["livetext"] = order(livePages[i]) }
  result.append(page)
}
let json = try JSONSerialization.data(withJSONObject: ["pages": result, "livetext": liveOK])
FileHandle.standardOutput.write(json)
