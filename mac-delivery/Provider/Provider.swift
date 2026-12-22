import FileProvider
import UniformTypeIdentifiers

final class Entry: NSObject, NSFileProviderItem {
    let grant: Grant?
    init(_ grant: Grant?) { self.grant = grant }
    var itemIdentifier: NSFileProviderItemIdentifier {
        grant.map { .init($0.token) } ?? .rootContainer
    }
    var parentItemIdentifier: NSFileProviderItemIdentifier { .rootContainer }
    var filename: String { grant?.name ?? "Mnemo" }
    var contentType: UTType { grant.map { UTType(filenameExtension: ($0.name as NSString).pathExtension) ?? .data } ?? .folder }
    var capabilities: NSFileProviderItemCapabilities { [.allowsReading] }
    var documentSize: NSNumber? { grant.map { NSNumber(value: $0.size) } }
    var itemVersion: NSFileProviderItemVersion {
        let v = Data((grant?.token ?? "root").utf8)
        return .init(contentVersion: v, metadataVersion: v)
    }
}

final class Directory: NSObject, NSFileProviderEnumerator {
    func invalidate() {}
    private func anchor(_ g: Grant?) -> NSFileProviderSyncAnchor {
        .init(Data((g?.token ?? "empty").utf8))
    }
    func enumerateItems(for observer: NSFileProviderEnumerationObserver, startingAt page: NSFileProviderPage) {
        if let grant = Grant.read() { observer.didEnumerate([Entry(grant)]) }
        observer.finishEnumerating(upTo: nil)
    }
    func enumerateChanges(for observer: NSFileProviderChangeObserver, from previous: NSFileProviderSyncAnchor) {
        let g = Grant.read()
        let old = String(decoding: previous.rawValue, as: UTF8.self)
        if old != g?.token {
            if UUID(uuidString: old) != nil { observer.didDeleteItems(withIdentifiers: [.init(old)]) }
            if let g { observer.didUpdate([Entry(g)]) }
        }
        observer.finishEnumeratingChanges(upTo: anchor(g), moreComing: false)
    }
    func currentSyncAnchor(completionHandler: @escaping (NSFileProviderSyncAnchor?) -> Void) {
        completionHandler(anchor(Grant.read()))
    }
}

final class Provider: NSObject, NSFileProviderReplicatedExtension {
    let manager: NSFileProviderManager?
    required init(domain: NSFileProviderDomain) { manager = NSFileProviderManager(for: domain) }
    func invalidate() {}
    func enumerator(for containerItemIdentifier: NSFileProviderItemIdentifier, request: NSFileProviderRequest) throws -> NSFileProviderEnumerator {
        guard [.rootContainer,.workingSet].contains(containerItemIdentifier) else { throw NSFileProviderError(.noSuchItem) }
        return Directory()
    }
    func item(for identifier: NSFileProviderItemIdentifier, request: NSFileProviderRequest, completionHandler: @escaping (NSFileProviderItem?, Error?) -> Void) -> Progress {
        if identifier == .rootContainer { completionHandler(Entry(nil),nil) }
        else if let g = Grant.read(), g.token == identifier.rawValue { completionHandler(Entry(g),nil) }
        else { completionHandler(nil,NSFileProviderError(.noSuchItem)) }
        return Progress()
    }
    func fetchContents(for id: NSFileProviderItemIdentifier, version: NSFileProviderItemVersion?, request: NSFileProviderRequest, completionHandler: @escaping (URL?, NSFileProviderItem?, Error?) -> Void) -> Progress {
        do {
            guard let g = Grant.read(), g.token == id.rawValue, let manager else { throw NSFileProviderError(.noSuchItem) }
            let url = try manager.temporaryDirectoryURL().appendingPathComponent(UUID().uuidString)
            try FileManager.default.copyItem(at: Grant.staged(g.token), to: url)
            guard Grant.read()?.token == g.token else { try? FileManager.default.removeItem(at: url); throw NSFileProviderError(.noSuchItem) }
            completionHandler(url,Entry(g),nil)
        } catch { completionHandler(nil,nil,error) }
        return Progress()
    }
    func createItem(basedOn itemTemplate: NSFileProviderItem, fields: NSFileProviderItemFields, contents url: URL?, options: NSFileProviderCreateItemOptions = [], request: NSFileProviderRequest, completionHandler: @escaping (NSFileProviderItem?, NSFileProviderItemFields, Bool, Error?) -> Void) -> Progress {
        completionHandler(nil,[],false,CocoaError(.fileWriteNoPermission)); return Progress()
    }
    func modifyItem(_ item: NSFileProviderItem, baseVersion version: NSFileProviderItemVersion, changedFields: NSFileProviderItemFields, contents newContents: URL?, options: NSFileProviderModifyItemOptions = [], request: NSFileProviderRequest, completionHandler: @escaping (NSFileProviderItem?, NSFileProviderItemFields, Bool, Error?) -> Void) -> Progress {
        completionHandler(nil,[],false,CocoaError(.fileWriteNoPermission)); return Progress()
    }
    func deleteItem(identifier: NSFileProviderItemIdentifier, baseVersion version: NSFileProviderItemVersion, options: NSFileProviderDeleteItemOptions = [], request: NSFileProviderRequest, completionHandler: @escaping (Error?) -> Void) -> Progress {
        completionHandler(CocoaError(.fileWriteNoPermission)); return Progress()
    }
}
