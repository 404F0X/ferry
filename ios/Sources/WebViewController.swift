import UIKit
import WebKit

/// Hosts the shared web UI (web/) and connects it to the Rust core, Bonjour and pickers.
final class WebViewController: UIViewController, WKScriptMessageHandlerWithReply, WKNavigationDelegate {
    private var web: WKWebView!
    private var picker: FilePicker!
    private var bonjour: Bonjour?
    private var info: [String: Any] = [:]
    private var started = false
    private let defaults = UserDefaults.standard

    private var name: String { defaults.string(forKey: "name") ?? "我的 iPad" }
    private var kind: String { UIDevice.current.userInterfaceIdiom == .pad ? "tablet" : "phone" }
    private var receivedDir: URL {
        FileManager.default.urls(for: .documentDirectory, in: .userDomainMask)[0].appendingPathComponent("Ferry", isDirectory: true)
    }

    override func loadView() {
        let cfg = WKWebViewConfiguration()
        cfg.userContentController.addScriptMessageHandler(self, contentWorld: .page, name: "ferry")
        web = WKWebView(frame: .zero, configuration: cfg)
        web.scrollView.isScrollEnabled = false
        web.scrollView.contentInsetAdjustmentBehavior = .never
        web.isOpaque = false
        web.backgroundColor = .systemBackground
        web.navigationDelegate = self
        view = web
    }

    override func viewDidLoad() {
        super.viewDidLoad()
        picker = FilePicker(host: self)
        if let dir = Bundle.main.url(forResource: "web", withExtension: nil) {
            web.loadFileURL(dir.appendingPathComponent("index.html"), allowingReadAccessTo: dir)
        }
    }

    private func deviceId() -> String {
        if let id = defaults.string(forKey: "device_id"), id.count == 16 { return id }
        let id = (0..<8).map { _ in String(format: "%02x", UInt8.random(in: 0...255)) }.joined()
        defaults.set(id, forKey: "device_id")
        return id
    }

    private func startCore() -> [String: Any] {
        if started { return info }
        let fm = FileManager.default
        let support = fm.urls(for: .applicationSupportDirectory, in: .userDomainMask)[0].appendingPathComponent("Ferry", isDirectory: true)
        try? fm.createDirectory(at: support, withIntermediateDirectories: true)
        try? fm.createDirectory(at: receivedDir, withIntermediateDirectories: true)
        info = Core.start(config: ["name": name, "kind": kind, "data_dir": support.path,
                                   "out_dir": receivedDir.path, "port": 0, "usb": "device"]) { [weak self] json in
            self?.web.evaluateJavaScript("window.__ferryEvent(\(json))", completionHandler: nil)
        }
        if info["error"] == nil {
            started = true
            let b = Bonjour(id: deviceId())
            b.onChange = { [weak self] peers in self?.push(["ev": "peers", "peers": peers]) }
            b.onPermission = { [weak self] ok in self?.push(["ev": "localnet", "ok": ok]) }
            b.publish(name: name, kind: kind, fp: info["fp"] as? String ?? "", port: info["port"] as? Int ?? 0)
            b.start()
            bonjour = b
        }
        return info
    }

    private func json(_ v: Any) -> String {
        guard let d = try? JSONSerialization.data(withJSONObject: v), let s = String(data: d, encoding: .utf8) else { return "null" }
        return s
    }

    private func push(_ event: [String: Any]) {
        web.evaluateJavaScript("window.__ferryEvent(\(json(event)))", completionHandler: nil)
    }

    func userContentController(_ userContentController: WKUserContentController, didReceive message: WKScriptMessage,
                               replyHandler: @escaping (Any?, String?) -> Void) {
        guard let body = message.body as? [String: Any], let op = body["op"] as? String else {
            replyHandler(nil, "bad message")
            return
        }
        switch op {
        case "init":
            var i = startCore()
            i["platform"] = "ipados"
            replyHandler(json(i), nil)
            bonjour?.resend()
        case "pick":
            picker.pick(anchor: web) { [weak self] list in replyHandler(self?.json(list) ?? "[]", nil) }
        case "call":
            let req = body["req"] as? [String: Any] ?? [:]
            DispatchQueue.global(qos: .userInitiated).async {
                let r = Core.call(req)
                DispatchQueue.main.async { replyHandler(self.json(r), nil) }
            }
        case "set_name":
            let n = (body["name"] as? String ?? "").trimmingCharacters(in: .whitespacesAndNewlines)
            if !n.isEmpty {
                defaults.set(n, forKey: "name")
                _ = Core.call(["cmd": "set_name", "name": n])
                bonjour?.publish(name: n, kind: kind, fp: info["fp"] as? String ?? "", port: info["port"] as? Int ?? 0)
            }
            replyHandler(json([String: Any]()), nil)
        case "open_folder":
            // Opens the Files app at On My iPad › Ferry › Ferry.
            if let url = URL(string: "shareddocuments://" + receivedDir.path) { UIApplication.shared.open(url) }
            replyHandler(json([String: Any]()), nil)
        case "open_settings":
            // The app's own Settings page holds the 本地网络 switch.
            if let url = URL(string: UIApplication.openSettingsURLString) { UIApplication.shared.open(url) }
            replyHandler(json([String: Any]()), nil)
        case "haptic":
            haptic(body["kind"] as? String ?? "light")
            replyHandler(nil, nil)
        default:
            replyHandler(nil, "unknown op")
        }
    }

    private func haptic(_ kind: String) {
        switch kind {
        case "success": UINotificationFeedbackGenerator().notificationOccurred(.success)
        case "error": UINotificationFeedbackGenerator().notificationOccurred(.error)
        case "selection": UISelectionFeedbackGenerator().selectionChanged()
        case "medium": UIImpactFeedbackGenerator(style: .medium).impactOccurred()
        default: UIImpactFeedbackGenerator(style: .light).impactOccurred()
        }
    }
}
