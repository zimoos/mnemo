import Foundation
import FileProvider

let domain = NSFileProviderDomain(identifier: .init("delivery"), displayName: "Mnemo")
struct Grant: Codable {
    let token: String
    let name: String
    let expires: Date
    let bytes: Data
    static var location: URL? {
        FileManager.default.containerURL(forSecurityApplicationGroupIdentifier: "YOURTEAMID.com.zimoos.mnemo.delivery")?.appendingPathComponent("current.plist")
    }
    static func read() -> Grant? {
        guard let location, let bytes = try? Data(contentsOf: location),
              let grant = try? PropertyListDecoder().decode(Self.self, from: bytes),
              grant.expires > Date() else { return nil }
        return grant
    }
    static func write(_ value: Grant?) throws {
        guard let location else { throw CocoaError(.fileNoSuchFile) }
        let data = try value.map { try PropertyListEncoder().encode($0) } ?? Data()
        try data.write(to: location, options: .atomic)
    }
}
