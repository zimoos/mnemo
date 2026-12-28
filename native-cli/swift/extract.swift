import AppKit
import AVFoundation
import CoreGraphics
import CoreMedia
import Foundation
import PDFKit
import UniformTypeIdentifiers
import Vision

private struct ExtractOutput: Codable {
    var media_type: String
    var uttype_description: String
    var extractor: String
    var text: String
    var metadata: [String: String]
}

private func ocrCGImage(_ cgImage: CGImage) -> String {
    let request = VNRecognizeTextRequest()
    request.recognitionLevel = .accurate
    request.recognitionLanguages = ["zh-Hans", "zh-Hant", "en-US"]
    request.usesLanguageCorrection = true

    let handler = VNImageRequestHandler(cgImage: cgImage, options: [:])
    do {
        try handler.perform([request])
    } catch {
        return ""
    }
    let observations = request.results ?? []
    var lines: [String] = []
    lines.reserveCapacity(observations.count)
    for obs in observations {
        if let candidate = obs.topCandidates(1).first {
            let s = candidate.string.trimmingCharacters(in: .whitespacesAndNewlines)
            if !s.isEmpty {
                lines.append(s)
            }
        }
    }
    return lines.joined(separator: "\n")
}

private func renderPDFPage(_ page: PDFPage) -> CGImage? {
    let bounds = page.bounds(for: .mediaBox)
    guard bounds.width > 0 && bounds.height > 0 else { return nil }
    // ~200 DPI relative to 72pt PDF units, capped to keep memory safe on huge poster pages.
    let rawScale: CGFloat = 200.0 / 72.0
    let maxDim: CGFloat = 2600.0
    let scale = min(rawScale, maxDim / max(bounds.width, bounds.height))
    let width = max(1, Int((bounds.width * scale).rounded()))
    let height = max(1, Int((bounds.height * scale).rounded()))

    guard let colorSpace = CGColorSpace(name: CGColorSpace.sRGB),
          let ctx = CGContext(
              data: nil,
              width: width,
              height: height,
              bitsPerComponent: 8,
              bytesPerRow: 0,
              space: colorSpace,
              bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue
          )
    else {
        return nil
    }
    ctx.setFillColor(red: 1, green: 1, blue: 1, alpha: 1)
    ctx.fill(CGRect(x: 0, y: 0, width: width, height: height))
    ctx.scaleBy(x: scale, y: scale)
    ctx.translateBy(x: -bounds.origin.x, y: -bounds.origin.y)
    page.draw(with: .mediaBox, to: ctx)
    return ctx.makeImage()
}

private func extractPDF(_ url: URL, typeDesc: String) -> ExtractOutput {
    guard let doc = PDFDocument(url: url) else {
        return ExtractOutput(
            media_type: "application/pdf",
            uttype_description: typeDesc,
            extractor: "macos-pdfkit-failed",
            text: "",
            metadata: [:]
        )
    }
    var meta: [String: String] = ["page_count": String(doc.pageCount)]
    if let attrs = doc.documentAttributes {
        if let t = attrs[PDFDocumentAttribute.titleAttribute] as? String, !t.isEmpty {
            meta["title"] = t
        }
        if let a = attrs[PDFDocumentAttribute.authorAttribute] as? String, !a.isEmpty {
            meta["author"] = a
        }
        if let s = attrs[PDFDocumentAttribute.subjectAttribute] as? String, !s.isEmpty {
            meta["subject"] = s
        }
    }
    var ocrPages = 0
    var sections: [String] = []
    sections.reserveCapacity(doc.pageCount)
    for i in 0..<doc.pageCount {
        guard let page = doc.page(at: i) else { continue }
        var pageText = (page.string ?? "").trimmingCharacters(in: .whitespacesAndNewlines)
        if pageText.count < 16, let cg = renderPDFPage(page) {
            let ocr = ocrCGImage(cg)
            if !ocr.isEmpty {
                pageText = ocr
                ocrPages += 1
            }
        }
        if !pageText.isEmpty {
            sections.append("[Page \(i + 1)]\n\(pageText)")
        }
    }
    if ocrPages > 0 {
        meta["ocr_pages"] = String(ocrPages)
    }
    return ExtractOutput(
        media_type: "application/pdf",
        uttype_description: typeDesc,
        extractor: ocrPages > 0 ? "macos-pdfkit+vision" : "macos-pdfkit",
        text: sections.joined(separator: "\n\n"),
        metadata: meta
    )
}

private func normalizeExifDate(_ raw: String) -> String {
    let trimmed = raw.trimmingCharacters(in: .whitespacesAndNewlines)
    let parts = trimmed.split(separator: " ", maxSplits: 1)
    guard let datePart = parts.first else { return trimmed }
    let isoDate = datePart.replacingOccurrences(of: ":", with: "-")
    if parts.count == 2 {
        return "\(isoDate) \(parts[1])"
    }
    return isoDate
}

private func countFaces(_ cgImage: CGImage) -> Int {
    let request = VNDetectFaceRectanglesRequest()
    let handler = VNImageRequestHandler(cgImage: cgImage, options: [:])
    do {
        try handler.perform([request])
    } catch {
        return 0
    }
    return request.results?.count ?? 0
}

private func extractImage(_ url: URL, mediaType: String, typeDesc: String) -> ExtractOutput {
    var meta: [String: String] = [:]
    var cgImage: CGImage?
    if let source = CGImageSourceCreateWithURL(url as CFURL, nil) {
        cgImage = CGImageSourceCreateImageAtIndex(source, 0, nil)
        if let props = CGImageSourceCopyPropertiesAtIndex(source, 0, nil) as? [CFString: Any] {
            if let w = props[kCGImagePropertyPixelWidth] as? Int {
                meta["width"] = String(w)
            }
            if let h = props[kCGImagePropertyPixelHeight] as? Int {
                meta["height"] = String(h)
            }
            if let exif = props[kCGImagePropertyExifDictionary] as? [CFString: Any] {
                if let dt = exif[kCGImagePropertyExifDateTimeOriginal] as? String, !dt.isEmpty {
                    meta["taken_at"] = normalizeExifDate(dt)
                } else if let dt = exif[kCGImagePropertyExifDateTimeDigitized] as? String, !dt.isEmpty {
                    meta["taken_at"] = normalizeExifDate(dt)
                }
            }
            if meta["taken_at"] == nil,
               let tiff = props[kCGImagePropertyTIFFDictionary] as? [CFString: Any],
               let dt = tiff[kCGImagePropertyTIFFDateTime] as? String, !dt.isEmpty {
                meta["taken_at"] = normalizeExifDate(dt)
            }
            if let gps = props[kCGImagePropertyGPSDictionary] as? [CFString: Any] {
                if let lat = gps[kCGImagePropertyGPSLatitude] as? Double {
                    let ref = (gps[kCGImagePropertyGPSLatitudeRef] as? String)?.uppercased() ?? "N"
                    let signedLat = ref == "S" ? -abs(lat) : abs(lat)
                    meta["gps_lat"] = String(format: "%.6f", signedLat)
                }
                if let lon = gps[kCGImagePropertyGPSLongitude] as? Double {
                    let ref = (gps[kCGImagePropertyGPSLongitudeRef] as? String)?.uppercased() ?? "E"
                    let signedLon = ref == "W" ? -abs(lon) : abs(lon)
                    meta["gps_lon"] = String(format: "%.6f", signedLon)
                }
            }
        }
    }
    if cgImage == nil, let nsImg = NSImage(contentsOf: url) {
        var rect = CGRect(origin: .zero, size: nsImg.size)
        cgImage = nsImg.cgImage(forProposedRect: &rect, context: nil, hints: nil)
    }
    let text = cgImage.map { ocrCGImage($0) } ?? ""
    if let cg = cgImage {
        meta["face_count"] = String(countFaces(cg))
    }
    return ExtractOutput(
        media_type: mediaType,
        uttype_description: typeDesc,
        extractor: "macos-vision-ocr",
        text: text,
        metadata: meta
    )
}

private func extractRichText(_ url: URL, mediaType: String, typeDesc: String) -> ExtractOutput {
    var attrs: NSDictionary?
    if let attrStr = try? NSAttributedString(url: url, options: [:], documentAttributes: &attrs) {
        return ExtractOutput(
            media_type: mediaType,
            uttype_description: typeDesc,
            extractor: "macos-nsattributedstring",
            text: attrStr.string.trimmingCharacters(in: .whitespacesAndNewlines),
            metadata: [:]
        )
    }
    return ExtractOutput(
        media_type: mediaType,
        uttype_description: typeDesc,
        extractor: "macos-uttype",
        text: "",
        metadata: [:]
    )
}

private func extractAV(_ url: URL, mediaType: String, typeDesc: String) -> ExtractOutput {
    let asset = AVURLAsset(url: url)
    var meta: [String: String] = [:]
    let sem = DispatchSemaphore(value: 0)
    var lines: [String] = []
    Task {
        if let duration = try? await asset.load(.duration) {
            let secs = CMTimeGetSeconds(duration)
            if secs.isFinite && secs > 0 {
                meta["duration_secs"] = String(format: "%.2f", secs)
                lines.append("duration_secs: \(String(format: "%.2f", secs))")
            }
        }
        if let tracks = try? await asset.load(.tracks) {
            let types = tracks.map { $0.mediaType.rawValue }
            if !types.isEmpty {
                meta["tracks"] = types.joined(separator: ",")
                lines.append("tracks: \(types.joined(separator: ", "))")
            }
        }
        if let items = try? await asset.load(.commonMetadata) {
            for item in items {
                guard let key = item.commonKey?.rawValue else { continue }
                if let val = try? await item.load(.stringValue), !val.isEmpty {
                    meta[key] = val
                    lines.append("\(key): \(val)")
                }
            }
        }
        sem.signal()
    }
    sem.wait()
    return ExtractOutput(
        media_type: mediaType,
        uttype_description: typeDesc,
        extractor: "macos-avfoundation",
        text: lines.joined(separator: "\n"),
        metadata: meta
    )
}

private func extractPlist(_ url: URL, mediaType: String, typeDesc: String) -> ExtractOutput {
    guard let data = try? Data(contentsOf: url),
          let obj = try? PropertyListSerialization.propertyList(from: data, options: [], format: nil)
    else {
        return ExtractOutput(
            media_type: mediaType,
            uttype_description: typeDesc,
            extractor: "macos-plist-failed",
            text: "",
            metadata: [:]
        )
    }
    let text = String(describing: obj)
    return ExtractOutput(
        media_type: mediaType,
        uttype_description: typeDesc,
        extractor: "macos-plist",
        text: text,
        metadata: [:]
    )
}

private func detectType(_ url: URL) -> UTType? {
    if let vals = try? url.resourceValues(forKeys: [.contentTypeKey]), let ut = vals.contentType {
        return ut
    }
    let ext = url.pathExtension
    if !ext.isEmpty {
        return UTType(filenameExtension: ext)
    }
    return nil
}

private func dupCString(_ string: String) -> UnsafeMutablePointer<CChar> {
    let utf8 = Array(string.utf8)
    let buf = UnsafeMutablePointer<CChar>.allocate(capacity: utf8.count + 1)
    utf8.withUnsafeBufferPointer { src in
        if let base = src.baseAddress {
            buf.initialize(from: UnsafeRawPointer(base).assumingMemoryBound(to: CChar.self), count: utf8.count)
        }
    }
    buf[utf8.count] = 0
    return buf
}

@_cdecl("mnemo_macos_extract")
public func mnemoMacOSExtract(
    _ pathPtr: UnsafePointer<UInt8>,
    _ pathLen: Int,
    _ hintPtr: UnsafePointer<UInt8>,
    _ hintLen: Int
) -> UnsafeMutablePointer<CChar> {
    let pathBytes = UnsafeBufferPointer(start: pathPtr, count: max(0, pathLen))
    let hintBytes = UnsafeBufferPointer(start: hintPtr, count: max(0, hintLen))
    let path = String(decoding: pathBytes, as: UTF8.self)
    let hint = String(decoding: hintBytes, as: UTF8.self)
    let url = URL(fileURLWithPath: path)

    let ut = detectType(url)
    let mediaType = ut?.preferredMIMEType ?? "application/octet-stream"
    let typeDesc = ut?.localizedDescription ?? ut?.identifier ?? "file"

    let out: ExtractOutput
    switch hint {
    case "pdf":
        out = extractPDF(url, typeDesc: typeDesc)
    case "image":
        out = extractImage(url, mediaType: mediaType, typeDesc: typeDesc)
    case "richtext":
        out = extractRichText(url, mediaType: mediaType, typeDesc: typeDesc)
    case "av":
        out = extractAV(url, mediaType: mediaType, typeDesc: typeDesc)
    case "plist":
        out = extractPlist(url, mediaType: mediaType, typeDesc: typeDesc)
    default:
        if let ut {
            if ut.conforms(to: .pdf) {
                out = extractPDF(url, typeDesc: typeDesc)
            } else if ut.conforms(to: .image) {
                out = extractImage(url, mediaType: mediaType, typeDesc: typeDesc)
            } else if ut.conforms(to: .audiovisualContent) {
                out = extractAV(url, mediaType: mediaType, typeDesc: typeDesc)
            } else if ut.conforms(to: .propertyList) {
                out = extractPlist(url, mediaType: mediaType, typeDesc: typeDesc)
            } else if ut.conforms(to: .rtf) || ut.conforms(to: .rtfd) {
                out = extractRichText(url, mediaType: mediaType, typeDesc: typeDesc)
            } else {
                out = ExtractOutput(
                    media_type: mediaType,
                    uttype_description: typeDesc,
                    extractor: "macos-uttype",
                    text: "",
                    metadata: ["uti": ut.identifier]
                )
            }
        } else {
            out = ExtractOutput(
                media_type: mediaType,
                uttype_description: typeDesc,
                extractor: "macos-uttype",
                text: "",
                metadata: [:]
            )
        }
    }

    let encoder = JSONEncoder()
    let data = (try? encoder.encode(out)) ?? Data("{\"media_type\":\"application/octet-stream\",\"uttype_description\":\"file\",\"extractor\":\"error\",\"text\":\"\",\"metadata\":{}}".utf8)
    let json = String(decoding: data, as: UTF8.self)
    return dupCString(json)
}

@_cdecl("mnemo_macos_free")
public func mnemoMacOSFree(_ ptr: UnsafeMutablePointer<CChar>?) {
    ptr?.deallocate()
}
