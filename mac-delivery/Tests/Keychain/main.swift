import CryptoKit
import Foundation
import LocalAuthentication
import Security

guard let group = Bundle.main.object(forInfoDictionaryKey: "MnemoGroup") as? String,
  group.hasSuffix(".check")
else { fatalError("Run only in the isolated verification group") }

// Signed test target only. Never request an interactive user presence check.
let id = UUID()
try Keys.add(id, SymmetricKey(size: .bits256))
let context = LAContext()
context.interactionNotAllowed = true
var query = Keys.query(id)
query[kSecUseAuthenticationContext as String] = context
query[kSecReturnData as String] = true
var result: CFTypeRef?
let status = SecItemCopyMatching(query as CFDictionary, &result)
try Keys.remove(id)
precondition(
  result == nil && (status == errSecInteractionNotAllowed || status == errSecAuthFailed),
  "Unexpected status: \(status)")
print("Keychain: add, non-interactive denial and removal passed")

func publish(lifetime: TimeInterval) throws -> Grant {
  let grant = Grant(
    token: UUID().uuidString, name: "check.pdf", expires: Date().addingTimeInterval(lifetime),
    size: 3, space: "check", item: UUID().uuidString)
  try Data([1, 2, 3]).write(to: Grant.staged(grant.token))
  try Grant.write(grant)
  return grant
}
let first = try publish(lifetime: 60)
let firstFile = try Grant.staged(first.token)
let second = try publish(lifetime: 60)
let secondFile = try Grant.staged(second.token)
try Grant.write(nil, replacing: first.token)
precondition(Grant.read()?.token == second.token)
precondition(!FileManager.default.fileExists(atPath: firstFile.path))
try Grant.write(nil, replacing: second.token)
precondition(Grant.read() == nil && !FileManager.default.fileExists(atPath: secondFile.path))
let expired = try publish(lifetime: -1)
let lastFile = try Grant.staged(expired.token)
precondition(Grant.read() == nil)
try Grant.write(nil)
precondition(!FileManager.default.fileExists(atPath: lastFile.path))
print("Single grant, replacement, stale timer, withdrawal and expiry passed")
