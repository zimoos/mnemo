import AppKit
import CryptoKit
import FileProvider
import LocalAuthentication
import Security

private struct EntryRecord: Codable {
  let id: UUID
  var alias: String
  let suffix: String
  let key: UUID
  var summary: [String: String] { ["id": id.uuidString, "alias": alias] }
}

// Private app container for encrypted objects. The app group exposes only
// the single authorized delivery, never the vault or a key.
struct Vault {
  private let folder: URL
  private let space: String
  private var catalog: URL { folder.appendingPathComponent("catalog.json") }
  private func blob(_ key: UUID) -> URL { folder.appendingPathComponent(key.uuidString + ".aea") }
  private let fm = FileManager.default
  private var entries: [EntryRecord] = []
  private var lease: Grant?
  private init(space: String) throws {
    guard space.count == 64, space.allSatisfy({ $0.isHexDigit }) else {
      throw VaultFailure.invalid_input
    }
    self.space = space
    folder = try fm.url(
      for: .applicationSupportDirectory, in: .userDomainMask, appropriateFor: nil, create: true
    ).appendingPathComponent("Vault/" + space)
    try fm.createDirectory(
      at: folder, withIntermediateDirectories: true, attributes: [.posixPermissions: 0o700])
  }

  private func save() throws {
    try JSONEncoder().encode(entries).write(to: catalog, options: .atomic)
  }
  private func selectFile() throws -> URL {
    let panel = NSOpenPanel()
    panel.canChooseDirectories = false
    panel.allowsMultipleSelection = false
    panel.prompt = "加密存入"
    NSApp.activate(ignoringOtherApps: true)
    guard panel.runModal() == .OK, let source = panel.url else { throw VaultFailure.cancelled }
    guard try source.resourceValues(forKeys: [.isRegularFileKey]).isRegularFile == true else {
      throw VaultFailure.invalid_input
    }
    return source
  }
  private func validate(_ name: String?) throws -> String {
    guard let name = name?.trimmingCharacters(in: .whitespacesAndNewlines),
      !name.isEmpty, !name.contains("/"), !name.contains(":"), name != ".", name != "..",
      name.rangeOfCharacter(from: .controlCharacters) == nil
    else { throw VaultFailure.invalid_input }
    return name
  }

  private mutating func store(alias: String, index: Int?) throws -> [String: Any] {
    guard !entries.enumerated().contains(where: { $0.offset != index && $0.element.alias == alias })
    else { throw VaultFailure.invalid_input }
    let source = try selectFile()
    let old = index.map { entries[$0] }
    let record = EntryRecord(
      id: old?.id ?? UUID(), alias: alias, suffix: source.pathExtension, key: UUID())
    let secret = SymmetricKey(size: .bits256)
    let url = blob(record.key)
    try CipherFile.transform(source, to: url, key: secret, encrypt: true)
    do {
      try Keys.add(record.key, secret)
      if let index { entries[index] = record } else { entries.append(record) }
      do { try save() } catch {
        try? Keys.remove(record.key)
        throw error
      }
    } catch {
      try? fm.removeItem(at: url)
      throw error
    }
    if let old { try retire(old) }
    return record.summary
  }
  private func retire(_ old: EntryRecord) throws {
    if let current = Grant.read(), current.item == old.id.uuidString {
      try Grant.write(nil, replacing: current.token)
      Grant.signal()
    }
    try Keys.remove(old.key)
    try fm.removeItem(at: blob(old.key))
  }
  private func provider(add: Bool) throws -> Bool {
    var status: Result<Bool, VaultFailure>?
    NSFileProviderManager.getDomainsWithCompletionHandler { domains, error in
      DispatchQueue.main.async {
        if let existing = domains.first(where: { $0.identifier == domain.identifier }) {
          status = .success(existing.userEnabled)
        } else if add && error == nil {
          NSFileProviderManager.add(domain) { error in
            DispatchQueue.main.async {
              status = error == nil ? .success(false) : .failure(.provider_disabled)
            }
          }
        } else {
          status = .failure(.provider_disabled)
        }
      }
    }
    let until = Date().addingTimeInterval(10)
    while status == nil && Date() < until {
      RunLoop.current.run(until: Date().addingTimeInterval(0.05))
    }
    guard let status else { throw VaultFailure.provider_disabled }
    return try status.get()
  }

  private mutating func execute(_ args: [String: String]) throws -> [String: Any] {
    guard let group = Grant.directory else { throw CocoaError(.fileWriteUnknown) }
    let fd = open(group.appendingPathComponent("vault.lock").path, O_CREAT | O_RDWR, 0o600)
    guard fd >= 0 else { throw CocoaError(.fileWriteUnknown) }
    defer { close(fd) }
    guard flock(fd, LOCK_EX | LOCK_NB) == 0 else { throw VaultFailure.busy }
    if fm.fileExists(atPath: catalog.path) {
      entries = try JSONDecoder().decode([EntryRecord].self, from: Data(contentsOf: catalog))
    }
    let active = Grant.read()
    if active == nil { try Grant.write(nil) }
    let op = args["op"]
    switch op {
    case "init": return ["provider_enabled": try provider(add: true)]
    case "add": return try store(alias: validate(args["alias"]), index: nil)
    case "list": return ["items": entries.map { $0.summary }]
    case "status":
      guard let active, active.space == space else { return ["status": "closed"] }
      return [
        "status": "ready", "id": active.item, "expires_at": active.expires.timeIntervalSince1970,
      ]
    case "revoke":
      if let active, active.space == space {
        try Grant.write(nil, replacing: active.token)
        Grant.signal()
      }
      return ["status": "closed"]
    default: break
    }
    guard let i = entries.firstIndex(where: { $0.id.uuidString == args["id"] }) else {
      throw VaultFailure.not_found
    }
    let item = entries[i]
    switch op {
    case "request":
      guard try provider(add: false) else { throw VaultFailure.provider_disabled }
      let purpose = try validate(args["purpose"])
      let secret = try Keys.get(item.key, reason: "允许将「\(item.alias)」交给访达 180 秒，用途为「\(purpose)」")
      let token = UUID().uuidString
      let file = try Grant.staged(token)
      try CipherFile.transform(blob(item.key), to: file, key: secret, encrypt: false)
      do {
        let name =
          item.suffix.isEmpty || item.alias.hasSuffix("." + item.suffix)
          ? item.alias : item.alias + "." + item.suffix
        let size = try file.resourceValues(forKeys: [.fileSizeKey]).fileSize ?? 0
        let grant = Grant(
          token: token, name: name, expires: Date().addingTimeInterval(180), size: size,
          space: space, item: item.id.uuidString)
        try Grant.write(grant)
        lease = grant
        Grant.signal()
        return [
          "status": "ready", "id": item.id.uuidString,
          "expires_at": grant.expires.timeIntervalSince1970,
        ]
      } catch {
        try? fm.removeItem(at: file)
        throw error
      }
    case "rename":
      let alias = try validate(args["alias"])
      guard !entries.contains(where: { $0.id != item.id && $0.alias == alias }) else {
        throw VaultFailure.invalid_input
      }
      _ = try Keys.get(item.key, reason: "将「\(item.alias)」重命名为「\(alias)」")
      entries[i].alias = alias
      try save()
      return entries[i].summary
    case "remove":
      _ = try Keys.get(item.key, reason: "删除保险箱中的「\(item.alias)」")
      entries.remove(at: i)
      try save()
      try retire(item)
      return ["deleted": true]
    case "replace":
      _ = try Keys.get(item.key, reason: "替换保险箱中的「\(item.alias)」")
      return try store(alias: item.alias, index: i)
    default: throw VaultFailure.invalid_input
    }
  }

  static func run() -> Never {
    _ = NSApplication.shared
    do {
      let args = try JSONDecoder().decode(
        [String: String].self, from: FileHandle.standardInput.readDataToEndOfFile())
      var vault = try Vault(space: args["space"] ?? "")
      let result = try vault.execute(args)
      let data = try JSONSerialization.data(withJSONObject: result)
      FileHandle.standardOutput.write(data + Data([10]))
      if let grant = vault.lease {
        while Grant.read()?.token == grant.token {
          RunLoop.current.run(until: Date().addingTimeInterval(1))
        }
        try? Grant.write(nil, replacing: grant.token)
        Grant.signal()
      }
      exit(0)
    } catch {
      let code = (error as? VaultFailure)?.rawValue ?? "vault_failed"
      print("{\"error\":\"\(code)\"}")
      exit(1)
    }
  }
}
