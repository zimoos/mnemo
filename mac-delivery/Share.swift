import FileProvider
import Foundation

let domain = NSFileProviderDomain(identifier: .init("delivery"), displayName: "Mnemo")

struct Grant: Codable {
  let token: String
  let name: String
  let expires: Date
  let size: Int
  let space: String
  let item: String

  static var directory: URL? {
    guard let group = Bundle.main.object(forInfoDictionaryKey: "MnemoGroup") as? String else {
      return nil
    }
    return FileManager.default.containerURL(forSecurityApplicationGroupIdentifier: group)
  }
  static var location: URL? { directory?.appendingPathComponent("current.plist") }
  static func staged(_ token: String) throws -> URL {
    guard UUID(uuidString: token) != nil, let directory else { throw CocoaError(.fileReadUnknown) }
    return directory.appendingPathComponent("grant-" + token)
  }
  private static func stored() -> Grant? {
    guard let location, let data = try? Data(contentsOf: location),
      let grant = try? PropertyListDecoder().decode(Self.self, from: data),
      UUID(uuidString: grant.token) != nil
    else { return nil }
    return grant
  }
  static func read() -> Grant? {
    guard let grant = stored(), grant.expires > Date() else { return nil }
    return grant
  }
  static func write(_ value: Grant?, replacing token: String? = nil) throws {
    guard let location, let directory else { throw CocoaError(.fileWriteUnknown) }
    let fd = open(directory.appendingPathComponent("grant.lock").path, O_CREAT | O_RDWR, 0o600)
    guard fd >= 0 else { throw CocoaError(.fileWriteUnknown) }
    defer { close(fd) }
    guard flock(fd, LOCK_EX) == 0 else { throw CocoaError(.fileWriteUnknown) }
    let previous = stored()
    if let token, previous?.token != token { return }
    if token == nil, value == nil, let previous, previous.expires > Date() { return }
    if let value {
      try PropertyListEncoder().encode(value).write(to: location, options: .atomic)
    } else if FileManager.default.fileExists(atPath: location.path) {
      try FileManager.default.removeItem(at: location)
    }
    if let previous, previous.token != value?.token {
      let file = try staged(previous.token)
      if FileManager.default.fileExists(atPath: file.path) {
        try FileManager.default.removeItem(at: file)
      }
    }
  }
  static func signal() {
    let manager = NSFileProviderManager(for: domain)
    for id: NSFileProviderItemIdentifier in [.rootContainer, .workingSet] {
      manager?.signalEnumerator(for: id) { _ in }
    }
  }
}
