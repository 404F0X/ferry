# Ferry/5 协议

除以下几点外，与 Ferry/4 的 PROTOCOL.md 相同：令牌认证、证书 pin、作业号、根承诺、日志与持久化、STATE/化身号续传、REPAIR、发布流程。

## 变化

- ALPN 为 `ferry/5`，HELLO 魔数为 `"FERRY5\0\x01"`，作业号、根和日志的 BLAKE3 派生标签都换成 `Ferry5 …`。
- DATA 头增加 1 字节 codec：`idx u32 + BLAKE3(原始块) 32B + codec u8`，codec 为 0 表示原始数据，1 表示 zstd。**哈希永远是原始字节的哈希**：收端先解压，再核对、写盘。解压输出的长度必须恰好等于该块的应有长度，超出容量直接报错，因此不怕解压炸弹。
- 收端在同一端口号上同时监听 TCP 和 UDP（QUIC）。两者都服务同一个作业，用同一个化身号。

## QUIC 映射

- 一条 QUIC 连接，TLS 1.3（证书 pin 与 Ferry/4 相同），`max_idle_timeout` 10 s，keepalive 1 s，`initial_rtt` 20 ms，开启连接迁移。
- **控制流**：发端打开一条双向流，依次传 HELLO → STATE → 多个 ACK → FIN → DONE/REPAIR/ERR，帧格式与 TCP 版相同。
- **数据**：每个块单独一条单向流，内容为 `idx + hash + codec + 载荷`，写完即 finish。最多同时 64 条流（`max_concurrent_uni_streams`），所以收端最多缓存约 64 MiB；每条流的接收窗口为 2 MiB，连接接收窗口为 72 MiB，发送窗口为 24 MiB。
- 发端有 64 个工作任务从共享队列取块。压缩的并发数受 CPU 核数的信号量限制。
- 连接断开时，这条连接上在途的块按 lane id 放回队列，然后重连。重连后对方化身号不变，说明只是网络断了，已收到的块直接确认；化身号变了，说明收端重启过，对已存块重新核对。
- **stateless reset**：密钥 = BLAKE3‑derive("Ferry5 stateless reset v1", 令牌)。收端重启后，收到旧连接的包会回复一个合法的 reset，发端立即重连，不用等 10 s。

## FerryCC（src/cc.rs）

- 每 1 个平滑 RTT 算作一轮。投递速率在约 1 个 RTT 的跨度上取样；受应用发送量限制时取到的样本，只能用来抬高估计，不能用来降低估计。
- 最大速率取最近 10 轮的最大值；最小 RTT 取 10 s 滑动窗口内的最小值。
- Startup：窗口每收到一个 ACK 就加上被确认的字节数（相当于每轮翻倍），直到连续 3 轮速率增长不足 25%。
- 稳态：窗口 = 增益 × 速率 × 最小 RTT + ACK 聚合余量，增益按轮循环 [2.5, 1.5, 2, 2, 2, 2, 2, 2]。quinn 的发送节奏为 1.25 × 窗口 ÷ 平滑 RTT。
- ACK 聚合余量（v2，0.7.1 起）：做法与 BBR 的 extra_acked 相同。在一个"确认周期"里，按估计速率应确认 速率 × 经过时间 字节；实际多确认的部分，就是 ACK 成批到达造成的突发。取最近 10 轮的最大值，上限是估计速率下 100 ms 的数据量。
  原因：真实 Wi‑Fi 会把帧和 ACK 攒成一批（A‑MPDU、块确认、TXOP），即使没有排队、没有丢包，平滑 RTT 也约为最小 RTT 的 2 倍（学校网络实测：最小 4.3 ms，平滑 8–10 ms）。v1 的窗口只有 2 × 速率 × 最小 RTT，按实际 RTT 算只够送出 1 倍于估计速率的数据：投递速率永远超不过自己的估计值，估计值也就涨不上去。实测 v1 约 7.7 MB/s，同一网络上 6 路 TCP 约 14.9 MB/s。`cc.rs` 的测试按不同的 ACK 突发间隔做了复现：间隔 8 ms 时 v1 只跑到链路的 55%，v2 能跑满。
- 设置里可以换 QUIC 的拥塞控制（Ferry v2 / v1 / quinn BBR / quinn Cubic），也可以打开"稀疏 ACK"：通过 ACK 频率扩展请求接收端每 10 个包才确认一次（最长等 2 ms），减少 Wi‑Fi 上 ACK 占用的空口时间。两者都只影响发送端。
- 丢包：一轮内丢失超过 8% 时，所有速率样本乘以 0.85 并退出 startup；低于 8% 的随机丢包不处理。持续拥塞（链路断开）时完全重置。
- 下限为 8 个 MTU。

## 自适应压缩

- 每块：级别为 0，或块小于 4 KiB → 原样发送。否则先对前 64 KiB 用 zstd‑1 试压，压后超过 95% → 原样；否则按当前级别压缩整块，压后超过 97% → 原样。
- 级别控制：每 250 ms 计算 网络占比 = 发送阻塞时间 ÷（编码时间 + 发送阻塞时间）。连续 2 次大于 0.65 就升一级，连续 2 次小于 0.30 就降一级；级别在 [0, 1, 2, 3, 5, 7, 9] 中移动，初始为 1。`--compress N` 固定级别，`--compress off` 关闭压缩。

## App 层（0.6 新增）

在 Ferry/5 的作业协议之前，多了一步"请求 → 用户确认"。三个新帧都是连接上的第一帧（QUIC 双向流或 TLS 连接），每个请求单独占一条连接：

| 类型 | 名称 | 方向 | 载荷 |
|---:|---|---|---|
| 9 | OFFER | 发→收 | JSON `{"name","kind","files":[{"name","size"}]}`，不超过 1 MiB |
| 10 | ACCEPT | 收→发 | 批次令牌 32B + 批次号 u64 |
| 11 | CANCEL | 发→收 | 批次令牌 32B：发送方放弃这一批 |

- 收端把请求交给界面，最多等 120 s；用户拒绝或超时时回 ERR `rejected`。等待期间，如果发送方断开，就当作撤回（界面收到 `offer_closed`）。
- 接受后，收端为这一批生成随机令牌。之后每个文件都是一个独立的 Ferry/5 作业，HELLO 里带这个令牌；收端只接受批次里列出的（文件名, 大小）。
- 收端取消：作废令牌，并标记批次。之后写入的块会被拒绝（ERR `canceled`），发送方重连时也会被拒绝，界面显示"对方已取消"。
- 发送方取消：先停掉所有连接，再尽力发一个 CANCEL，收端界面随即显示"已取消"。
- App 模式下，完成的文件改名后放进用户可见的目录（Windows：下载\Ferry；iPad：文件 › Ferry），重名时加 " (1)"。同一个文件再发一次会得到新的副本，不会只回放旧回执。断点续传仍然按"描述"识别作业，所以中断后重新发起请求，也能接着之前的进度传。
- 设备身份：首次启动时生成 ECDSA P‑256 自签名证书。mDNS/Bonjour 的 TXT 记录：`id`（随机设备号）、`n`（名称）、`k`（tablet/desktop/laptop/phone）、`fp`（证书 DER 的 SHA‑256）、`v=5`。服务类型为 `_ferry._udp`，端口就是收端的 UDP/TCP 端口。

## 数据线（0.7 新增，src/usb.rs）

苹果的 usbmux（iTunes、Sideloadly 用的就是它）能把电脑上的一条 TCP 连接，经 USB 线接到 iPad 上的某个端口。限制是**只有电脑能发起连接**。

- 电脑（`usb: "host"`）：连接 `127.0.0.1:27015`（Windows 的 Apple Mobile Device Service），发 `Listen`，收到 `Attached`（`ConnectionType = USB`）后，用 `Connect{DeviceID, PortNumber = htons(47319)}` 打开到 iPad 中转端口的隧道，写入 `FERRYCTL`，然后双方各发一条 hello：`{name, kind, fp, port}`，帧格式是 4 字节大端长度加 JSON。
- iPad（`usb: "device"`）：在 `127.0.0.1:47319` 上运行中转端口。
- 电脑 → iPad：每条传输通道都是一次 `Connect` 到 iPad 的 Ferry 端口，里面跑正常的 TLS + Ferry 协议。
- iPad → 电脑：iPad 在控制连接上发 `{"open": "<16 字节随机 id 的 hex>"}`；电脑再 `Connect` 到中转端口，写入 `FERRYTUN` 和这个 id，然后把这条连接直接交给自己的接收端（`Server::adopt`）。中转端口按 id 把它交给正在等待的发送方。
- 传输：只用 TCP（usbmux 不转发 UDP），固定 8 条通道，不设拥塞控制算法；压缩、分块校验和断点续传都和 Wi‑Fi 一样。拔线后对端从列表中消失，同一个 id 在重新插上后恢复，正在重试的传输会找到新的隧道，从断点继续。
- 测试：`lab/fake_usbmuxd.py` 按真实格式实现了 Listen/Attached/Detached/Connect；`SIGUSR1` 模拟拔线，`SIGUSR2` 模拟插回。
