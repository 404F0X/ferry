import UIKit
import PhotosUI
import UniformTypeIdentifiers

/// "照片和视频" (PHPicker, originals, no transcoding) or "文件" (Files app). Both hand
/// the core real file paths inside the app's temporary directory.
final class FilePicker: NSObject, UIDocumentPickerDelegate, PHPickerViewControllerDelegate {
    private weak var host: UIViewController?
    private var done: (([[String: Any]]) -> Void)?

    init(host: UIViewController) {
        self.host = host
    }

    func pick(anchor: UIView, completion: @escaping ([[String: Any]]) -> Void) {
        done = completion
        let sheet = UIAlertController(title: nil, message: nil, preferredStyle: .actionSheet)
        sheet.addAction(UIAlertAction(title: "照片和视频", style: .default) { _ in self.photos() })
        sheet.addAction(UIAlertAction(title: "文件", style: .default) { _ in self.documents() })
        // On iPad a tap outside the popover runs the cancel action.
        sheet.addAction(UIAlertAction(title: "取消", style: .cancel) { _ in self.finish([]) })
        if let pop = sheet.popoverPresentationController {
            pop.sourceView = anchor
            pop.sourceRect = CGRect(x: anchor.bounds.midX, y: anchor.bounds.midY + 60, width: 1, height: 1)
            pop.permittedArrowDirections = [.up, .down]
        }
        host?.present(sheet, animated: true)
    }

    private func documents() {
        let vc = UIDocumentPickerViewController(forOpeningContentTypes: [UTType.item], asCopy: true)
        vc.allowsMultipleSelection = true
        vc.delegate = self
        host?.present(vc, animated: true)
    }

    func documentPicker(_ controller: UIDocumentPickerViewController, didPickDocumentsAt urls: [URL]) {
        finish(urls.compactMap(entry))
    }

    func documentPickerWasCancelled(_ controller: UIDocumentPickerViewController) {
        finish([])
    }

    private func photos() {
        var cfg = PHPickerConfiguration()
        cfg.selectionLimit = 0
        cfg.preferredAssetRepresentationMode = .current   // send the original (HEIC/HEVC), no re-encode
        let vc = PHPickerViewController(configuration: cfg)
        vc.delegate = self
        host?.present(vc, animated: true)
    }

    func picker(_ picker: PHPickerViewController, didFinishPicking results: [PHPickerResult]) {
        picker.dismiss(animated: true)
        if results.isEmpty { finish([]); return }
        let base = FileManager.default.temporaryDirectory.appendingPathComponent("Picked", isDirectory: true)
        let group = DispatchGroup()
        let lock = NSLock()
        var out = [[String: Any]?](repeating: nil, count: results.count)
        for (i, r) in results.enumerated() {
            let p = r.itemProvider
            let ids = p.registeredTypeIdentifiers
            let type = ids.first { id in
                guard let t = UTType(id) else { return false }
                return t.conforms(to: .movie) || t.conforms(to: .image)
            } ?? ids.first
            guard let type = type else { continue }
            group.enter()
            p.loadFileRepresentation(forTypeIdentifier: type) { url, _ in
                defer { group.leave() }
                guard let url = url else { return }
                // The provided file disappears after this callback: copy it out now.
                var name = p.suggestedName ?? "IMG_\(i + 1)"
                if (name as NSString).pathExtension.isEmpty {
                    let ext = url.pathExtension.isEmpty ? (UTType(type)?.preferredFilenameExtension ?? "dat") : url.pathExtension
                    name += "." + ext
                }
                let dir = base.appendingPathComponent(UUID().uuidString, isDirectory: true)
                do {
                    try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
                    let dest = dir.appendingPathComponent(name)
                    try FileManager.default.copyItem(at: url, to: dest)
                    let e = self.entry(dest)
                    lock.lock(); out[i] = e; lock.unlock()
                } catch {}
            }
        }
        group.notify(queue: .main) { self.finish(out.compactMap { $0 }) }
    }

    private func entry(_ url: URL) -> [String: Any]? {
        guard let a = try? FileManager.default.attributesOfItem(atPath: url.path),
              (a[.type] as? FileAttributeType) == .typeRegular,
              let size = a[.size] as? NSNumber else { return nil }
        return ["path": url.path, "name": url.lastPathComponent, "size": size.int64Value]
    }

    private func finish(_ list: [[String: Any]]) {
        let d = done
        done = nil
        d?(list)
    }
}
