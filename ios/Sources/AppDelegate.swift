import UIKit

@main
final class AppDelegate: UIResponder, UIApplicationDelegate {
    var window: UIWindow?
    private var bgTask: UIBackgroundTaskIdentifier = .invalid

    func application(_ application: UIApplication,
                     didFinishLaunchingWithOptions launchOptions: [UIApplication.LaunchOptionsKey: Any]?) -> Bool {
        let w = UIWindow(frame: UIScreen.main.bounds)
        w.rootViewController = WebViewController()
        w.makeKeyAndVisible()
        window = w
        // A transfer stalls when the screen locks; keep it awake while Ferry is open.
        application.isIdleTimerDisabled = true
        return true
    }

    // iOS suspends apps in the background; ask for the extra time it allows so an
    // ongoing transfer can keep going briefly (it resumes when the app comes back).
    func applicationDidEnterBackground(_ application: UIApplication) {
        bgTask = application.beginBackgroundTask(withName: "ferry-transfer") { [weak self] in
            guard let self = self else { return }
            application.endBackgroundTask(self.bgTask)
            self.bgTask = .invalid
        }
    }

    func applicationWillEnterForeground(_ application: UIApplication) {
        if bgTask != .invalid {
            application.endBackgroundTask(bgTask)
            bgTask = .invalid
        }
    }
}
