import AppKit
import CryptoKit
import FileProvider
import LocalAuthentication
import Security

enum VaultFailure: String, Error {
  case keychain, cancelled, not_found, provider_disabled, invalid_input, busy
}

enum Keys {
  static func query(_ id: UUID) -> [String: Any] {
    [
      kSecClass as String: kSecClassGenericPassword,
      kSecAttrService as String: "com.zimoos.mnemo.vault",
      kSecUseDataProtectionKeychain as String: true,
      kSecAttrAccount as String: id.uuidString,
    ]
  }
  static func add(_ id: UUID, _ key: SymmetricKey) throws {
    guard
      let access = SecAccessControlCreateWithFlags(
        nil, kSecAttrAccessibleWhenUnlockedThisDeviceOnly, .userPresence, nil)
    else { throw VaultFailure.keychain }
    var q = query(id)
    q[kSecAttrAccessControl as String] = access
    q[kSecValueData as String] = key.withUnsafeBytes { Data($0) }
    guard SecItemAdd(q as CFDictionary, nil) == errSecSuccess else { throw VaultFailure.keychain }
  }
  static func get(_ id: UUID, reason: String) throws -> SymmetricKey {
    let ctx = LAContext()
    ctx.localizedReason = reason
    defer { ctx.invalidate() }
    var q = query(id)
    q[kSecUseAuthenticationContext as String] = ctx
    q[kSecReturnData as String] = true
    var item: CFTypeRef?
    let status = SecItemCopyMatching(q as CFDictionary, &item)
    if status == errSecUserCanceled || status == errSecAuthFailed { throw VaultFailure.cancelled }
    guard status == errSecSuccess, let data = item as? Data, data.count == 32 else {
      throw VaultFailure.keychain
    }
    return SymmetricKey(data: data)
  }
  static func remove(_ id: UUID) throws {
    let status = SecItemDelete(query(id) as CFDictionary)
    guard status == errSecSuccess || status == errSecItemNotFound else {
      throw VaultFailure.keychain
    }
  }
}
