# Ferry · 局域网传文件（Windows + iPad）

同一个界面（你之前定下的 iOS 风格原型）跑在两端，底层是同一个 Rust 核心：

- **传输**：QUIC + 自写拥塞控制 FerryCC（Wi‑Fi 丢包不降速），UDP 不通时自动改走 TCP；按块自适应 zstd 压缩；断点续传；BLAKE3 逐块校验。实测数据见 `docs/PERFORMANCE.md`。
- **发现**：mDNS / Bonjour（`_ferry._udp`）。Windows 用 mdns-sd，iPad 用系统 Bonjour，两边互相可见。
- **先问再收**：对方点"接受"才开始传；任何一方都能中途取消；发送方取消时，接收方会立刻收到通知。
- **身份**：每台设备第一次启动时生成自己的证书，并通过发现广播证书指纹；连接时按指纹校验，再走 TLS 1.3。注意：这和 AirDrop/LocalSend 一样是"同一局域网内信任广播"，同网段的攻击者可以冒充设备名（见下文"安全边界"）。

```
core/      Rust 核心（传输、续传、Node API、C ABI），也有命令行工具 ferry
web/       界面（HTML/JS），两端共用；浏览器直接打开 index.html 是模拟模式
desktop/   Windows 外壳（Tauri 2）+ mDNS 发现
ios/       iPad 外壳（Swift：WKWebView、Bonjour、照片/文件选取）
lab/       丢包/延迟/断网测试床和自动化测试
.github/workflows/build.yml   在 GitHub 上编出 Windows 安装包和 iPad 的 .ipa
```

## 一、在 GitHub 上编译（不需要 Mac）

1. 在 GitHub 新建一个**私有**仓库（比如 `ferry`），然后在本目录里执行：
   ```sh
   git init && git add . && git commit -m "Ferry 0.6"
   git branch -M main
   git remote add origin https://github.com/<你的用户名>/ferry.git
   git push -u origin main
   ```
2. 打开仓库的 **Actions** 页面，等 `build` 跑完（Windows 约 10 分钟，iPad 约 10 分钟）。
3. 在这次运行的页面底部 **Artifacts** 里下载：
   - `Ferry-Windows`：里面的 `Ferry_0.6.0_x64-setup.exe` 是安装包；
   - `Ferry-iPad`：里面的 `Ferry-iPad.ipa`。

`lab` 任务会在 Linux 上跑一遍传输测试；它失败不影响另外两个包。

## 二、装到 Windows

运行 `Ferry_0.6.0_x64-setup.exe`。安装包没有代码签名，SmartScreen 会拦一下，点"更多信息 → 仍要运行"。
第一次打开时，Windows 防火墙会问是否允许访问网络：**勾选"专用网络"并允许**，否则 iPad 找不到它。
收到的文件存在 `下载\Ferry`。可以把文件直接拖进窗口，也可以点中间的"+"选择文件。

## 三、装到 iPad（用 Windows 上的 Sideloadly）

iPadOS 17.6.1 装不了 TrollStore（它只支持到 17.0），所以用免费 Apple ID 侧载，**签名 7 天后过期**，到期后重新装一次即可，数据不会丢。

1. Windows 上安装 Sideloadly（sideloadly.io），以及 Apple 的 USB 驱动（装 iTunes 或"Apple 设备"应用）。
2. 用数据线连接 iPad，在 iPad 上点"信任此电脑"。
3. 把 `Ferry-iPad.ipa` 拖进 Sideloadly，填入 Apple ID，点 Start。建议用一个小号 Apple ID。
4. iPad 上：设置 › 隐私与安全性 › **开发者模式** → 打开，按提示重启。
5. iPad 上：设置 › 通用 › VPN 与设备管理 › 点你的 Apple ID → **信任**。
6. 第一次打开 Ferry 时，系统会问"是否允许查找本地网络上的设备"，**选允许**。如果点了"不允许"，Ferry 的界面会直接告诉你，并给出"前往设置开启"的按钮（设置 › Ferry › 本地网络）。这个弹窗只会在 App 处于前台、第一次真正访问局域网时出现；Ferry 只在启动后的前台阶段开始搜索设备，所以不会因为在后台被系统静默拒绝。

收到的文件在"文件" App › 我的 iPad › Ferry › Ferry。发送时可以选"照片和视频"（发原图，不转码）或"文件"。
**传输时请让 Ferry 留在前台**：iPadOS 会在后台约 30 秒后挂起它；回到前台后，传输会从断点继续。

## 四、开始用

两台设备连同一个 Wi‑Fi（Windows 插网线连同一个路由器也行），打开 Ferry，几秒内就会在"附近"里看到对方。
右上角齿轮可以改设备名。设备超过 4 台时，第 4 个位置变成"其他 N 台"，点开可以搜索。

如果互相看不到：
- 学校或公司的 Wi‑Fi 常开着"客户端隔离"或屏蔽 mDNS，同一个 Wi‑Fi 下的设备之间互相不通。换成家里的路由器，或者用手机开热点，两台都连上；
- Windows 防火墙没有放行"专用网络"；
- Windows 把当前网络标记成了"公用网络"：设置 › 网络 › 属性 › 改为"专用"。

## 五、数据线直连（iPad ↔ Windows）

用 USB‑C 线把 iPad 插到电脑上，两边都打开 Ferry，iPad 会出现在设备里，头像右下角有一个蓝色的 **USB** 标记。
这时传输完全走数据线，不经过 Wi‑Fi：没有 Wi‑Fi、学校网络隔离设备、防火墙拦截，都不影响它。

需要的条件：
- Windows 上装了苹果的设备驱动（装过 iTunes 或"Apple 设备"App 就有；装 Sideloadly 时你已经装过了）。它提供 `Apple Mobile Device Service`，Ferry 通过它和 iPad 通信；
- iPad 插上后点过"信任这台电脑"（用 Sideloadly 装 App 时已经信任过）；
- iPad 上的 Ferry 要在前台。

同一台 iPad 如果在 Wi‑Fi 和数据线上都能看到，只显示数据线那一个；16 MB 以上的文件会**同时走数据线和 Wi‑Fi**，两条链路的速度相加（设置里可以关掉）。传输中拔掉线再插回去，会从断点继续。

查看速度：齿轮 › 诊断信息，每个文件一行，里面会写 `via tcp`，开头一行是 `-> cable (usb-…)`。
线的规格决定上限：USB 2.0 的线（很多随机附带的充电线）大约 30–40 MB/s，USB 3 及以上的线才能更快。

## 本机开发与测试

```sh
cargo build --release -p ferry_core --bins --examples
sudo python3 -B lab/test_ferry5.py       # 13 项传输/续传/断网测试（需要 root）
sudo python3 -B lab/test_node.py         # 8 项双端测试：接受/拒绝/多文件/双向取消/撤回/错误指纹/多地址/进度平滑
sudo python3 -B lab/test_usb.py          # 7 项数据线测试（假 usbmuxd）：双向、拒绝、取消、拔线再插续传、线不在时报错
# Linux 上运行桌面端（需要 libwebkit2gtk-4.1-dev）：
cargo run -p ferry_desktop
```

## 已验证 / 未验证

**已验证（在这次的 Linux 沙箱里）**：
- 核心库的 13 + 8 + 7 项自动化测试；数据线部分用一个按真实协议实现的假 usbmuxd 测试，两个方向都跑满了模拟线路（400 Mbit/s 时约 47 MB/s）；
- 桌面端在 Linux 上真实运行：两个实例经 veth 互相发现，用模拟点击完整走完"选文件 → 点设备 → 对方弹窗接受 → 传完、文件一致"；
- 界面在 Chrome 里的浅色/深色、多设备、设置面板截图检查；
- 核心库和桌面端能针对 Windows 目标完成编译检查。

**未验证**：
- iPad 端：这台机器没有 macOS，Swift 代码没有编译过，**第一次跑 Actions 时 iPad 任务有可能报错**，把日志贴给我；
- Windows 真机运行；
- iPad 和 Windows 之间真实的 Bonjour 互通；
- 真实 Wi‑Fi 下的速度；
- 数据线模式在真实的 iPad + Windows 上的表现（协议按苹果 usbmuxd 的格式实现，但没有真机验证过）。

## 安全边界

- 指纹来自局域网广播，没有带外核对。同网段的攻击者可以冒充一台设备，但对方仍然要在"接受"面板里点确认，才可能收到你的文件。
- 接收端只接受请求里列出的文件（名字和大小都要对得上）；不会覆盖已有文件，重名时自动改成"名字 (1)"。
- 数据线模式：iPad 上的中转端口只监听本机回环地址，Wi‑Fi 上的其他设备连不到；每条隧道里仍然是 TLS 1.3 加指纹校验，和 Wi‑Fi 模式一样。
- 解压缩有长度上限，不怕解压炸弹；每一块都按发送方给出的 BLAKE3 校验。
