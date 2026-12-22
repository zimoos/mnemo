import AppleArchive
import CryptoKit
import Foundation
import System

// Apple Encrypted Archive handles framing, authentication and streaming.
enum CipherFile {
  static func transform(_ source: URL, to destination: URL, key: SymmetricKey, encrypt: Bool) throws
  {
    guard
      let input = ArchiveByteStream.fileStream(
        path: FilePath(source.path), mode: .readOnly, options: [], permissions: [])
    else { throw CocoaError(.fileReadUnknown) }
    defer { try? input.close() }
    guard
      let output = ArchiveByteStream.fileStream(
        path: FilePath(destination.path), mode: .writeOnly, options: [.create, .exclusiveCreate],
        permissions: [.ownerRead, .ownerWrite])
    else { throw CocoaError(.fileWriteUnknown) }
    var done = false
    defer {
      if !done {
        try? output.close()
        try? FileManager.default.removeItem(at: destination)
      }
    }
    if encrypt {
      let context = ArchiveEncryptionContext(
        profile: .hkdf_sha256_aesctr_hmac__symmetric__none, compressionAlgorithm: .none)
      try context.setSymmetricKey(key)
      guard
        let stream = ArchiveByteStream.encryptionStream(
          writingTo: output, encryptionContext: context)
      else { throw CocoaError(.fileWriteUnknown) }
      _ = try ArchiveByteStream.process(readingFrom: input, writingTo: stream)
      try stream.close()
    } else {
      guard let context = ArchiveEncryptionContext(from: input),
        context.profile == .hkdf_sha256_aesctr_hmac__symmetric__none
      else { throw CocoaError(.fileReadCorruptFile) }
      try context.setSymmetricKey(key)
      guard
        let stream = ArchiveByteStream.decryptionStream(
          readingFrom: input, encryptionContext: context)
      else { throw CocoaError(.fileReadCorruptFile) }
      _ = try ArchiveByteStream.process(readingFrom: stream, writingTo: output)
      try stream.close()
    }
    try output.close()
    done = true
  }
}
