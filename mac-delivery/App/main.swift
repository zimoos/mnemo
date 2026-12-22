import AppKit
import CryptoKit
import FileProvider
import LocalAuthentication

#if MNEMO_SAMPLE
// The URL scheme handles synthetic samples only. Real grants use the signed CLI bridge.
enum Sample: String {
    case identity, company
    var name: String { self == .identity ? "身份证正面" : "营业执照" }
    func image(_ token: String) throws -> Data {
        let image = NSImage(size: .init(width: 960, height: 600))
        image.lockFocus()
        (self == .identity ? NSColor.systemIndigo : NSColor.systemTeal).setFill()
        NSRect(x:0,y:0,width:960,height:600).fill()
        for (text, size, y) in [("MNEMO   /   SAMPLE", 26, 492), (name, 68, 308),
            ("合成样本 · 无真实身份信息",32,214), (String(token.prefix(8)),24,64)] {
            (text as NSString).draw(at: .init(x:64,y:y),withAttributes:[
                .font: NSFont.systemFont(ofSize: CGFloat(size), weight:.medium),
                .foregroundColor: NSColor.white])
        }
        image.unlockFocus()
        guard let tiff = image.tiffRepresentation, let bytes = NSBitmapImageRep(data:tiff)?.representation(using:.png,properties:[:])
        else { throw CocoaError(.fileWriteUnknown) }
        return bytes
    }
}

final class Host: NSObject, NSApplicationDelegate {
    private var context: LAContext?
    private var expiry: Timer?
    private var current: String?
    private let manager = NSFileProviderManager(for: domain)
    func applicationDidFinishLaunching(_ note: Notification) {
        NSFileProviderManager.getDomainsWithCompletionHandler { domains,error in
            if !domains.contains(where: { $0.identifier == domain.identifier }) && error == nil {
                NSFileProviderManager.add(domain) { _ in }
            }
        }
        if let g = Grant.read() { if g.space == "sample" { current = g.token; schedule(g) } }
        else { try? Grant.write(nil); refresh() }
    }
    private func refresh() {
        for id: NSFileProviderItemIdentifier in [.rootContainer,.workingSet] {
            manager?.signalEnumerator(for:id) { _ in }
        }
    }
    private func report(_ token:String,_ state:String,_ digest:String = "") {
        guard let url=URL(string:"http://127.0.0.1:18463/native/\(token)") else {return}
        var request=URLRequest(url:url)
        request.httpMethod="POST"
        request.httpBody=Data("\(state) \(digest)".utf8)
        URLSession.shared.dataTask(with:request).resume()
    }
    private func schedule(_ grant:Grant) {
        expiry?.invalidate()
        expiry=Timer.scheduledTimer(withTimeInterval:max(0.1,grant.expires.timeIntervalSinceNow),repeats:false){ [weak self] _ in
            self?.close(grant.token)
        }
    }
    private func close(_ token:String) {
        guard token == current else { return }
        context?.invalidate(); context=nil
        expiry?.invalidate()
        do { try Grant.write(nil, replacing: token) } catch { report(token,"error"); return }
        current=nil
        refresh()
        report(token,"closed")
    }
    func application(_ application:NSApplication, open urls:[URL]) {
        guard let url=urls.first, url.scheme=="mnemo-delivery", let verb=url.host,
            let uuid=UUID(uuidString:url.lastPathComponent) else {return}
        let token=uuid.uuidString.lowercased()
        if verb=="close" { close(token); return }
        NSFileProviderManager.getDomainsWithCompletionHandler { domains,error in
            let ready = error == nil && domains.contains { $0.identifier == domain.identifier && $0.userEnabled }
            DispatchQueue.main.async {
                if verb=="probe" { self.report(token,ready ? "enabled":"disabled");return }
                guard let sample=Sample(rawValue:verb) else {return}
                guard ready else {self.report(token,"disabled");return}
                self.authorize(token,sample)
            }
        }
    }
    private func authorize(_ token:String,_ sample:Sample) {
        if let old=current { close(old) }
        let auth=LAContext()
        auth.localizedFallbackTitle=""
        guard auth.canEvaluatePolicy(.deviceOwnerAuthenticationWithBiometrics,error:nil), auth.biometryType == .touchID else {
            report(token,"unavailable");return
        }
        context=auth;current=token
        NSApp.activate(ignoringOtherApps:true)
        auth.evaluatePolicy(.deviceOwnerAuthenticationWithBiometrics,localizedReason:"将「\(sample.name)」合成样本放入 Mnemo，供本机上传体验页选择。"){ ok,_ in
            DispatchQueue.main.async {
                guard self.current == token, self.context === auth else {return}
                self.context=nil
                guard ok else {self.current=nil; self.report(token,"cancelled");return}
                do {
                    let bytes=try sample.image(token)
                    try bytes.write(to: Grant.staged(token), options: .atomic)
                    let grant=Grant(token:token,name:sample.name+".png",expires:Date().addingTimeInterval(180),size:bytes.count,space:"sample",item:sample.rawValue)
                    try Grant.write(grant)
                    self.schedule(grant)
                    self.refresh()
                    self.report(token,"ready",SHA256.hash(data:bytes).map{String(format:"%02x",$0)}.joined())
                } catch { self.report(token,"error") }
            }
        }
    }
}
#else
final class Host: NSObject, NSApplicationDelegate {
    func applicationDidFinishLaunching(_ note: Notification) {
        NSFileProviderManager.getDomainsWithCompletionHandler { domains,error in
            if !domains.contains(where: { $0.identifier == domain.identifier }) && error == nil {
                NSFileProviderManager.add(domain) { _ in }
            }
            if Grant.read() == nil { try? Grant.write(nil) }
            Grant.signal()
        }
    }
}
#endif
if CommandLine.arguments.dropFirst().first == "--vault" { Vault.run() }
let app=NSApplication.shared
let host=Host()
app.delegate=host
app.run()
