import Foundation

/// Publishes and browses `_ferry._udp` with Apple's Bonjour. Windows uses mdns-sd for the
/// same service, so they see each other. (Raw multicast would need an Apple entitlement
/// that sideloaded apps cannot get; Bonjour does not.)
final class Bonjour: NSObject, NetServiceBrowserDelegate, NetServiceDelegate {
    private let type = "_ferry._udp."
    private let myId: String
    private var published: NetService?
    private let browser = NetServiceBrowser()
    private var services: [NetService] = []
    private var peers: [String: [String: Any]] = [:]
    var onChange: (([[String: Any]]) -> Void)?

    init(id: String) {
        myId = id
        super.init()
        browser.delegate = self
    }

    func publish(name: String, kind: String, fp: String, port: Int) {
        let txt: [String: Data] = ["id": Data(myId.utf8), "n": Data(name.utf8), "k": Data(kind.utf8),
                                   "fp": Data(fp.utf8), "v": Data("5".utf8)]
        let record = NetService.data(fromTXTRecord: txt)
        if let s = published {
            s.setTXTRecord(record)   // rename: update in place
            return
        }
        let s = NetService(domain: "local.", type: type, name: myId, port: Int32(port))
        s.setTXTRecord(record)
        s.publish()
        published = s
    }

    func start() {
        browser.searchForServices(ofType: type, inDomain: "local.")
    }

    func resend() {
        emit()
    }

    func netServiceBrowser(_ browser: NetServiceBrowser, didFind service: NetService, moreComing: Bool) {
        if service.name == myId { return }
        service.delegate = self
        services.append(service)
        service.resolve(withTimeout: 10)
    }

    func netServiceBrowser(_ browser: NetServiceBrowser, didRemove service: NetService, moreComing: Bool) {
        services.removeAll { $0 == service }
        if peers.removeValue(forKey: service.name) != nil { emit() }
    }

    func netServiceDidResolveAddress(_ sender: NetService) {
        update(sender)
        sender.startMonitoring()   // TXT changes (the other side renamed itself)
    }

    func netService(_ sender: NetService, didUpdateTXTRecord data: Data) {
        update(sender)
    }

    func netService(_ sender: NetService, didNotResolve errorDict: [String: NSNumber]) {
        services.removeAll { $0 == sender }
    }

    private func update(_ s: NetService) {
        guard let addrs = s.addresses,
              let ip = addrs.compactMap(Bonjour.ipv4).first(where: Bonjour.isPrivate) else { return }
        let txt = s.txtRecordData().map { NetService.dictionary(fromTXTRecord: $0) } ?? [:]
        func str(_ k: String) -> String? { txt[k].flatMap { String(data: $0, encoding: .utf8) } }
        guard let fp = str("fp"), fp.count == 64, str("id") != myId else { return }
        peers[s.name] = ["id": str("id") ?? s.name, "name": str("n") ?? s.name, "kind": str("k") ?? "desktop",
                         "fp": fp, "addr": ip, "port": s.port]
        emit()
    }

    private func emit() {
        let list = peers.values.sorted { ($0["name"] as? String ?? "") < ($1["name"] as? String ?? "") }
        onChange?(list)
    }

    static func ipv4(_ d: Data) -> String? {
        return d.withUnsafeBytes { (raw: UnsafeRawBufferPointer) -> String? in
            guard raw.count >= MemoryLayout<sockaddr_in>.size else { return nil }
            var sin = raw.loadUnaligned(as: sockaddr_in.self)
            guard sin.sin_family == sa_family_t(AF_INET) else { return nil }
            var buf = [CChar](repeating: 0, count: Int(INET_ADDRSTRLEN))
            guard inet_ntop(AF_INET, &sin.sin_addr, &buf, socklen_t(INET_ADDRSTRLEN)) != nil else { return nil }
            return String(cString: buf)
        }
    }

    static func isPrivate(_ ip: String) -> Bool {
        let p = ip.split(separator: ".").compactMap { Int($0) }
        guard p.count == 4 else { return false }
        return p[0] == 10 || (p[0] == 192 && p[1] == 168) || (p[0] == 172 && (16...31).contains(p[1])) || (p[0] == 169 && p[1] == 254)
    }
}
