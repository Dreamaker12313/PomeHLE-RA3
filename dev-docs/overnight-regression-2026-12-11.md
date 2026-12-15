# 2026-12-11 华为游戏库回归记录

范围：手机游戏库 37 项。首轮仅观察约 15 秒启动并记录截图和日志，不能据此判断实际玩法、声音、输入或稳定性。无同场景旧版对照，所有问题均标记回归未确认。

版本：工作区基于 e87f1d35，包含原有未提交改动；首轮隔离测试 APK SHA-256 `99f62b080605507fa0cc3f49173a85b1118b1217703b51b4d1d185146f8804e2`。修复系统版本后测试 APK SHA-256 `c1800428ab112e5c846e2b49be823246490e6d80c0a99bcf2c60abba89951bba`。测试用临时沙盒 `PomeHLE_overnight_sandbox`，不是用户原沙盒。

保护存档：建立隔离副本以前，9mm 启动将原 `Documents/dateS` 从 80 字节追加至 100 字节；AC2 新建了原本不存在的 `Documents/saveData.bin`。未清数据、卸载或覆盖既有存档；隔离运行时检查原沙盒未变化。

版本覆盖：怪物猎人 P2G 其中一版存在原单游戏 `--system-version=7.0` 覆盖；本轮没有更改用户设置，因此该结果不能代表自动选择。

证据目录：`/private/tmp/pomehle-overnight/device-20261210T145821.377344Z/`（逐游戏日志及菜单截图）；原始清单和总结为同目录 `summary.json`，截图人工观察为 `/private/tmp/pomehle-overnight/visual-review.json`。临时目录可能被系统清理，接手前应归档。

| # | 游戏 / 版本 | 实际 iOS 与来源 | 本轮到达阶段及现象 | 状态 |
|---|---|---|---|---|
| 1 | 9mm / 1.0.3 | 7.1；Info.plist DTPlatformVersion="7.1" | L2；游戏标题画面，显示触摸提示 | 跳过待操作（玩法、音画未验） |
| 2 | AC2 / 1.0.1 | 2.2.1；Info.plist DTSDKName="iphoneos2.2.1" -> 2.2.1 (DTPlatformVersion missing) | L2；语言选择界面 | 跳过待操作（玩法、音画未验） |
| 3 | Bioshock / 1.3.5 | 7.1；Info.plist DTPlatformVersion="7.1" | L2；Unreal Engine 启动标志 | 跳过待操作（玩法、音画未验） |
| 4 | RE VS. / 1.10.20 | 4.2；Info.plist DTSDKName="iphoneos4.2" -> 4.2 (DTPlatformVersion="4.2 Seed 2" invalid) | L2；标题画面及 Tap 提示 | 跳过待操作（玩法、音画未验） |
| 5 | BUG PANIC / 1.0.10 | 7.0；Info.plist DTPlatformVersion="7.0" | L1；无截图；日志记录 GKLocalPlayer alias 未实现导致 panic | 已修复并真机复测原崩溃；玩法待测 |
| 6 | Warlords / 2.11 | 8.1；Info.plist DTPlatformVersion="8.1" | L3；主菜单，显示 New Game / Load | 跳过待操作（玩法、音画未验） |
| 7 | daioujou / 1.0.8 | 6.1；Info.plist DTPlatformVersion="6.1" | L2；标题画面及游戏提示弹窗 | 跳过待操作（玩法、音画未验） |
| 8 | DeadRising / 2.20.01 | 4.2；Info.plist DTSDKName="iphoneos4.2" -> 4.2 (DTPlatformVersion="4.2 Seed 2" invalid) | L2；Game Center 登录提示弹窗，后续阶段未知 | 跳过待操作（玩法、音画未验） |
| 9 | Death Rally / 4.0.2 | 8.1；Info.plist DTPlatformVersion="8.1" | L3；主菜单/车库，显示 Full Game、Options 等 | 跳过待操作（玩法、音画未验） |
| 10 | deathsmiles / 1.0.19 | 7.1；Info.plist DTPlatformVersion="7.1" | L2；标题画面，显示 Start | 跳过待操作（玩法、音画未验） |
| 11 | 地下城与勇士 / 1.2.2 | 4.3；Info.plist DTPlatformVersion="4.3" | L2；标题画面，提示触摸屏幕 | 跳过待操作（玩法、音画未验） |
| 12 | DoDonPachiR / 1.1.7 | 7.0；Info.plist DTPlatformVersion="7.0" | L2；标题画面 | 跳过待操作（玩法、音画未验） |
| 13 | Driver / 1.1.1 | 3.1；Info.plist DTSDKName="iphoneos3.1" -> 3.1 (DTPlatformVersion missing) | L2；昏暗车辆画面，可能为片头，无法确认可操作阶段 | 跳过待操作（玩法、音画未验） |
| 14 | DungeonHunter2 / 1.0.0 | 4.1；Info.plist DTSDKName="iphoneos4.1" -> 4.1 (DTPlatformVersion="4.1 GM" invalid) | L2；游戏标题画面 | 跳过待操作（玩法、音画未验） |
| 15 | Espgaluda2 / 1.1.8 | 7.0；Info.plist DTPlatformVersion="7.0" | L2；标题画面，显示 Touch to Start | 跳过待操作（玩法、音画未验） |
| 16 | feanor2i / 1.0.6 | 4.3；Info.plist DTPlatformVersion="4.3" | L2；标题画面，显示 Touch to Start | 跳过待操作（玩法、音画未验） |
| 17 | Fieldrunners / 1.8.180368 | 9.3.5；fallback to highest implemented profile 9.3.5 (Info.plist DTPlatformVersion="11.2" is not yet implemented) | L1；本次无截图，日志记录启动与图形初始化，无法确认画面阶段 | 跳过待操作（玩法、音画未验） |
| 18 | Fieldrunners2 / 1.9.180445 | 9.3.5；fallback to highest implemented profile 9.3.5 (Info.plist DTPlatformVersion="11.2" is not yet implemented) | L1；本次无截图；日志记录 ObjC 对象处理处 panic | 仍失败（崩溃；回归未确认） |
| 19 | HoldEm / 1.1 | 7.1.2；global default 7.1.2 (DTPlatformVersion=None, DTSDKName=Some("(SDK_NAME)") unavailable or invalid) | L3；主菜单，显示 Single Player、Multiplayer、Settings 等 | 跳过待操作（玩法、音画未验） |
| 20 | 百鬼大戦絵巻 / 1.5.10 | 8.0；Info.plist DTPlatformVersion="8.0" | L2；标题画面，显示点击开始 | 跳过待操作（玩法、音画未验） |
| 21 | IchimenBancho  Store / 1.0.0 | 8.2；Info.plist DTPlatformVersion="8.2" | L3；标题/入口菜单，显示 Start、Options | 跳过待操作（玩法、音画未验） |
| 22 | Inotia2Luone / 1.1.7 | 5.0；Info.plist DTPlatformVersion="5.0" | L2；标题画面，显示 Touch to Start | 跳过待操作（玩法、音画未验） |
| 23 | 艾诺迪亚3 / 1.4.6 | 9.3.5；fallback to highest implemented profile 9.3.5 (Info.plist DTPlatformVersion="10.1" is not yet implemented) | L2；标题画面，显示 Touch to Start | 跳过待操作（玩法、音画未验） |
| 24 | S. Odyssey / 1.0.0 | 4.2；Info.plist DTSDKName="iphoneos4.2" -> 4.2 (DTPlatformVersion="4.2 Seed 2" invalid) | L2；游戏标题画面 | 跳过待操作（玩法、音画未验） |
| 25 | KOF-i 2012 / 1.0.1 | 5.0；Info.plist DTPlatformVersion="5.0" | L2；显示中断数据恢复确认弹窗；尚未操作 | 跳过待操作（玩法、音画未验） |
| 26 | MHP2G / 1.00.10 | 8.4；Info.plist DTPlatformVersion="8.4" | L1；本次无截图；日志记录 AAC 到 PCM 音频转换尚未实现而 panic | 仍失败（崩溃；回归未确认） |
| 27 | 怪物猎人P2G / 1.00.02 | 7.0；explicit --system-version=7.0 override | L1；本次无截图；日志记录 AAC 到 PCM 音频转换尚未实现而 panic | 仍失败（崩溃；回归未确认） |
| 28 | ModernCombat4 / 1.2.1 | 7.1；Info.plist DTPlatformVersion="7.1" | L1；截图为黑屏，尚不能区分加载中或异常 | 跳过待操作（玩法、音画未验） |
| 29 | mushi2AC / 1.0.7 | 7.0；Info.plist DTPlatformVersion="7.0" | L2；游戏标题画面 | 跳过待操作（玩法、音画未验） |
| 30 | mushi2AC / 1.0.4 | 5.0；Info.plist DTPlatformVersion="5.0" | L2；游戏标题画面 | 跳过待操作（玩法、音画未验） |
| 31 | NFS Shift 2 / 1.2.93 | 5.0；Info.plist DTPlatformVersion="5.0" | L1；本次无截图；日志记录 NSString 断言 panic | 仍失败（两处字符串崩溃已修，现缺 AudioQueue 时间线；回归未确认） |
| 32 | nova3 / 1.0.5 | 7.1；Info.plist DTPlatformVersion="7.1" | L2；游戏标题画面 | 跳过待操作（玩法、音画未验） |
| 33 | DNF地下城与勇士 / 1.0.1 | 6.0；Info.plist DTPlatformVersion="6.0" | L2；标题画面；截图方向侧转，需确认设备实际显示方向 | 跳过待操作（玩法、音画未验） |
| 34 | Real Racing 2 / 1.13.03 | 6.0；Info.plist DTPlatformVersion="6.0" | L3；车库/菜单；截图方向侧转，需确认设备实际显示方向 | 跳过待操作（玩法、音画未验） |
| 35 | Real Racing 3 / 4.0.5 | 9.0；Info.plist DTPlatformVersion="9.0" | L2；游戏启动/加载画面 | 跳过待操作（玩法、音画未验） |
| 36 | Red Alert / 1.7.0 | 4.2；Info.plist DTSDKName="iphoneos4.2" -> 4.2 (DTPlatformVersion="4.2 Seed 2" invalid) | L3；游戏中文主菜单 | 跳过待操作（玩法、音画未验） |
| 37 | 战神之怒 / 7301.784 | 5.0；Info.plist DTPlatformVersion="5.0" | L2；画面昏暗，疑似开场画面，不能确认具体游戏阶段 | 跳过待操作（玩法、音画未验） |

## 共享问题和接手步骤

- BUG PANIC：GKLocalPlayer 缺失 alias，待实现并验证离线语义。
- Fieldrunners 2：Objective-C 对象解包 panic，需继续分析调用栈。
- 两版 MHP2G：ExtAudioFile AAC 到 PCM 转换未实现，正在处理。
- NFS Shift 2：NSString URL 百分号编码断言，正在处理。
- MC4 黑屏、Fieldrunners 无画面证据；需延长观察并核验。截图仅代表单帧，方向异常需真机进一步核实。
- 默认系统版本修复：修正 iOS 5.0 的 libc++ 兼容判断及最低系统版本单整数解析；49,280 组选择对照无优先级和回退变化，352 项 Rust 测试通过。修复后设备复测尚在进行。
- 原沙盒隔离测试不能取代用户实际存档长期回归；音频和玩法尚需在实际游戏中验证。

### 交接补充

- 逐游戏原始日志和清单已压缩到 `dev-docs/regression-evidence/2026-12-11/first-round-logs.tar.gz`；截图仍在上述临时目录。
- P2G AAC 路线：复用 `AudioFile` 压缩包索引和 `FrameDecoder::new_aac`，按包维护解码状态；准确处理 CAF `pakt` 的有效帧、首尾填充、seek、EOF 和格式校验，保证 PCM 与帧数一致。自动审批以子任务只读权限为由拒绝对 `src/audio.rs` 的写入，本轮未实现，需在允许修改时继续。
- 版本修复复测已确认艾诺迪亚 2、拳皇 i 2012、虫姬 1.0.4 启动时 iOS 5.0 正确报告 `libc++=true` 且观察期内未记录 panic；NFS Shift 2 仍发生与版本无关的 NSString 编码断言。以上不等于通过完整玩法。

- 第二版修复 APK SHA-256 `3e825d6cc91b474d2706f6646d5c9d18fb7e2718c99cc2c8d294c32f97b1acc7`，安装与隔离标记经 SHA 校验。新增共享 `GKPlayer.alias`（离线行为对照本机 Apple GameKit；旧版 iOS 未直接验证）及 NSString 百分号转义。354 项 Rust 测试通过，1 项忽略。
- BUG PANIC 修复后在华为显示标题画面（L2），未见原 `alias` panic；尚未验证关卡、声音和输入，不能标记完整可玩。原日志及复测日志位于 `framework-fix-retest-logs.tar.gz`。
- NFS Shift 2 已越过 URL 编码断言，随后在 `ns_string.rs` 字符串比较选项 512 上触发新 panic，仍失败，回归未确认。拳皇 i 2012 与生化危机 VS 对照启动观察未记录新 panic，不能推断完整玩法通过。

- 后续实现 `NSForcedOrderingSearch`（包括与大小写、数字选项组合），356 项 Rust 测试通过，1 项忽略；现有 Unicode 规范等价及其他比较选项仍不完整。隔离 APK SHA-256 `3c45240d715c1825ba8ee27fc9323523a9ddf2621d161b595c0ba8a981b095e5`。
- NFS 新版真机已越过上述两处字符串错误，现因 `_AudioQueueCreateTimeline` 未实现而 panic；保留为仍失败，继续调查共享 AudioQueue 接口。BUG PANIC 对照仍显示标题，玩法尚未验证。
- NFS 最新日志归档在 `compare-fix-retest-logs.tar.gz`。AudioQueue 时间线后续方向：分配队列所属 guest timeline 句柄并追踪时间不连续代次；播放时间基于已 unqueue 帧数和 OpenAL sample offset，不能固定返回 0；需处理队列耗尽、重置、seek 和 timeline 释放。当前只是只读方案，未实现。
- 手机测试结束后已覆盖安装正常存档目录版本（APK SHA-256 `20ef66e67791236a96bf8ff5efdec1495e0249d71740a0ba2b8c93bc4c4a22d9`），APK 中确认 `PomeHLE_sandbox` 且无隔离目录标记；未在正常存档版本里启动游戏。
- AudioQueue 实现注意：discontinuity 为 1 字节且每个 timeline 独立记录 generation；时间戳复用现有 `AudioTimeStamp`，以已 unqueue 帧数加 OpenAL sample offset 计算，不重复累计 processed。需验证暂停、自然耗尽、reset、重复 Start 不重播、两个 timeline 各自观察 discontinuity，以及句柄释放；设备时间轴不得冒充队列相对时间。
