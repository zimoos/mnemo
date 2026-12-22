import CryptoKit
import Foundation

let fm = FileManager.default
let dir = fm.temporaryDirectory.appendingPathComponent(UUID().uuidString)
try fm.createDirectory(at: dir, withIntermediateDirectories: true)
defer { try? fm.removeItem(at: dir) }
let input = dir.appendingPathComponent("input")
let sealed = dir.appendingPathComponent("sealed")
let output = dir.appendingPathComponent("output")
let key = SymmetricKey(size: .bits256)
for size in [0, 31, 3 * 1024 * 1024 + 57] {
  let source = Data(repeating: 0x5C, count: size)
  try source.write(to: input)
  try CipherFile.transform(input, to: sealed, key: key, encrypt: true)
  try CipherFile.transform(sealed, to: output, key: key, encrypt: false)
  let opened = try Data(contentsOf: output)
  precondition(opened == source)
  try fm.removeItem(at: output)
  var bytes = try Data(contentsOf: sealed)
  bytes[bytes.count / 2] ^= 1
  try bytes.write(to: sealed)
  do {
    try CipherFile.transform(sealed, to: output, key: key, encrypt: false)
    fatalError("accepted corrupt ciphertext")
  } catch { precondition(!fm.fileExists(atPath: output.path)) }
  try fm.removeItem(at: sealed)
}
print("Archive round trips and tamper rejection passed")
