import Foundation

/// Thin wrapper over the Rust core's C ABI (JSON in, JSON out).
enum Core {
    static var handler: ((String) -> Void)?

    static func start(config: [String: Any], onEvent: @escaping (String) -> Void) -> [String: Any] {
        handler = onEvent
        guard let data = try? JSONSerialization.data(withJSONObject: config),
              let cfg = String(data: data, encoding: .utf8) else { return ["error": "bad config"] }
        let p = cfg.withCString { ferry_start($0, coreEvent) }
        return take(p)
    }

    static func call(_ req: [String: Any]) -> [String: Any] {
        guard let data = try? JSONSerialization.data(withJSONObject: req),
              let s = String(data: data, encoding: .utf8) else { return ["error": "bad request"] }
        let p = s.withCString { ferry_call($0) }
        return take(p)
    }

    private static func take(_ p: UnsafeMutablePointer<CChar>?) -> [String: Any] {
        guard let p = p else { return ["error": "no reply"] }
        let s = String(cString: p)
        ferry_free(p)
        return (try? JSONSerialization.jsonObject(with: Data(s.utf8))) as? [String: Any] ?? ["error": "bad reply"]
    }
}

/// Called by Rust on its own threads; hop to the main thread for WebKit.
private func coreEvent(_ json: UnsafePointer<CChar>?) {
    guard let json = json else { return }
    let s = String(cString: json)
    DispatchQueue.main.async { Core.handler?(s) }
}
