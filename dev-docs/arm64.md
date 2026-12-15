# ARM64（AArch64）实验支持开发记录

状态：**第 1、2 层完成；第 3 层 ARM64 原型通过；Fieldrunners arm64 已在 macOS
宿主上跑到标题页/主菜单 UI，并产生真实像素**。AArch64 CPU、64 位地址空间、ARM64
Mach-O 装载、dyld 绑定、64 位 ObjC 运行时、HLE↔guest 调用桥、自建最小 iOS 11
ARM64 ObjC/UIKit App、EAGLContext/CAEAGLLayer、软件 GLES 光栅化层以及 Foundation
对象模型的第一批子集均已实现并有测试。Fieldrunners 现在能完成 `UIApplicationMain`
→ `NSMainNibFile`（`initWithCoder:` 解档）→ `AppController
applicationDidFinishLaunching:` → `EAGLView updateView` →
`UserInterface renderWithElapsedTime:`，EAGL 上下文成为 current、
`presentRenderbuffer:` 被调用 101 次，100 帧无 blocked，并输出 320×480 的标题页
帧（`/tmp/fr_frames/frame0.png`，仓库副本见 `dev-docs/arm64-evidence/`）。

这只证明 **标题页/主菜单 UI 已经真正绘制**；还没有验证触摸进入菜单或实际玩法，
也没有把游戏事件循环接到宿主 run loop。当前第一阻塞是 **真实帧循环与 UIKit 事件
注入**，其次是标题页背景层/纹理效果和剩余 Foundation/ABI 覆盖。窗口/触摸仍是宿主侧
模型，这不等于通用 iOS 11 兼容。

目标：以 iOS 11 为首个兼容目标，让 PomeHLE 能运行 ARM64 iOS 应用。实验功能默认关闭，
只有设置 `POMEHLE_ARM64_EXPERIMENTAL=1` 才允许 `Arm64Session::boot()/boot_app()` 进入；
现有 ARMv6/ARMv7 路径、32 位默认系统版本、配置与存档不受影响。禁止改游戏
`Info.plist`、按包名特判、改 `system_version` 冒充支持；不提交游戏文件，不自行推送发布。

## 1. 32 位基线（改动前）

```
cargo test --lib
# test result: ok. 362 passed; 0 failed; 1 ignored
```

## 2. 写死 32 位假设的清单

只列会直接影响 ARM64 的假设；“处理”列说明本轮是否已隔离。

| 位置 | 现有假设 | 影响 | 处理 |
| --- | --- | --- | --- |
| `src/mem.rs:26` | `pub type GuestUSize = u32` | 访客地址、长度、分配全部 32 位 | 新增独立 `src/mem64.rs`，未改 `Mem` |
| `src/mem.rs:38` | `type VAddr = GuestUSize` | 页表、区域、分配器按 32 位寻址 | 同上，arm64 不使用该类型 |
| `src/mem.rs:49` | `Ptr<T>(VAddr, PhantomData)` | 所有访客指针 32 位，含 `ConstPtr`/`MutPtr` | arm64 路径暂不暴露 `Ptr`，直接用 `u64` |
| `src/abi.rs:26` | `GuestFunction(ConstVoidPtr)`，PC 含 Thumb 位 | 函数指针 32 位且编码 Thumb 状态 | arm64 分支待做，不得复用 Thumb 位语义 |
| `src/cpu.rs` | `regs: [u32; 16]`、`cpsr`、`fpscr` | ARM32 寄存器组与状态字 | 新增 `src/cpu/arm64.rs`，独立 31×u64 + SP/PC/PSTATE |
| `src/mach_o.rs` | 只接受 `CPU_TYPE_ARM`，`is_64bit()` 直接报错 | 64 位 Mach-O 无法加载 | 新增按架构的 FAT 切片选择；装载器待做 |
| `src/dyld.rs` | 指针宽度、重定位、符号表按 32 位解析 | ARM64 绑定/重定位不可用 | 未开始 |
| `src/objc/objects.rs:50` | `pub type id = MutPtr<objc_object>` | ObjC 对象指针 32 位，`class_t` 布局 32 位 | 未开始 |
| `src/environment.rs:614` | 按 ARMv7 未滑动 Mach-O 处理镜像 | 镜像基址/入口假设 32 位 | 未开始 |

原则：**不全局把 `u32` 换成 `u64`**。位宽相关的东西各走各的类型，共享的框架行为
（文件系统、音频、GLES 等）保持原样。

## 3. 已实现

### 3.1 架构类型与切片分流（第 1 层）

- `src/arch.rs`：`GuestArch::{Arm32, Arm64}`，`pointer_bits()`、`macho_cputype()`。
- `src/mach_o.rs`：`select_fat_slice_for_arch(bytes, arch)`。
  - `Arm32` 分支就是原逻辑（armv7 > armv7s > armv7f > armv6 > all），所以现有游戏选择不变。
  - `Arm64` 分支只接受 `CPU_TYPE_ARM64` 且 64 位小端 thin Mach-O；`arm64e`（subtype 2）
    明确拒绝，因为 JIT 不支持 PAC 指令，宁可报“没有可用 ARM64 切片”也不在运行期崩。
  - `select_fat_slice()` 保留为 `Arm32` 包装，调用点无需改动。
  - `detect_thin_arch()` 按 magic 判断 `0xfeedface` / `0xfeedfacf`。
- 新增 4 个单测：双架构 FAT 下 32 位仍选 armv7、arm64 选 arm64；arm64e/位宽不符被拒；
  magic 检测；以及原有的 ARM32 排序/回退测试全部保留。

### 3.2 AArch64 CPU 后端（第 2 层 a）

- `src/cpu/dynarmic_wrapper/lib64.cpp`：dynarmic A64 JIT 封装。
  - 内存访问走 `A64Bus` 函数指针表，不依赖 32 位 `Mem`。
  - `svc` 停机并返回立即数，作为 HLE 调用入口（与 32 位 `svc` 机制对应）。
  - 未定义指令、断点、解释器回退、内存错误分别映射为不同状态码。
  - store-exclusive 用单线程比较写入实现，失败返回 false，不 abort。
- `src/cpu/dynarmic_wrapper/a64.rs`：Rust FFI 绑定（31 个通用寄存器、SP、PC、PSTATE、FPCR/FPSR）。
- `build.rs`：`DYNARMIC_FRONTENDS=A32;A64`，同时编译 `lib64.cpp`。
- `src/cpu/arm64.rs`：`Cpu64`，以及 Apple ARM64 ABI 的常量
  （x0–x7 参数、x0 返回值、x8 间接结果、x16/x17 过程内暂存、x29/x30 帧/链接、SP 16 字节对齐）。
  总线回调逐字节读写，未对齐访问和跨页访问按真实两次访问处理。

### 3.3 最小 ARM64 Mach-O 装载器

- `src/mach_o64.rs`：`load_arm64_image()`。
  - 从 FAT 中取 arm64 切片，校验 `LC_SEGMENT_64` 文件范围后再写内存。
  - 跳过 `__PAGEZERO`（否则会白白映射低 4 GiB），单段 vmsize 上限 512 MiB。
  - 段先整体零填充再写入文件内容，虚拟尾部保持为零。
  - 入口优先 `LC_MAIN`（按 `__TEXT` 的 fileoff 换算），回退 `LC_UNIXTHREAD` 的 PC。
  - 记录链接的 dylib 名称，供后续 dyld 层使用。
  - 入口必须落在某个段的 `[vmaddr, vmaddr+vmsize)` 内，而不是只看 4 KiB 页是否映射。

### 3.4 dyld 绑定与 HLE trampoline

- `src/dyld64.rs`：解释 `LC_DYLD_INFO_ONLY` 的 rebase / bind / lazy_bind 字节码。
  - 每个导入符号分配一个 8 字节 trampoline：`svc #index; ret`。stub 的
    `ldr x16; br x16` 会跳到 trampoline，`ret` 用调用者设置的 `x30` 返回，
    因此 HLE 调用对 guest 看起来就是普通函数调用。
  - 未实现的符号也会绑定并记录在 `unresolved` 里，让执行能继续到下一个阻塞点，
    而不是第一次缺符号就停住。
  - 支持 `DO_BIND_ULEB_TIMES_SKIPPING_ULEB`、`ADD_ADDR_*` 等压缩形式。
  - `ADD_ADDR_ULEB` 按**有符号 64 位**处理：ld64 会把负数位移写成
    0xffff_ffff_ffff_fce0 这类补码，按无符号解释会直接越界。
  - `LC_DYLD_CHAINED_FIXUPS` 明确报错，不静默跳过。
  - 一个 trampoline arena（0x5_0000_0000，64 KiB）保存 8192 个入口。

### 3.5 64 位访客地址空间（第 2 层 b 的基础）

- `src/mem64.rs`：稀疏页表（4 KiB 页），键是 `u64`；前 4 KiB 为 null guard；
  重叠映射、null guard 内映射显式报错；支持非页对齐段映射。
- 单测直接证明 `0x1_2345_6789` 这类地址读写不会落到低 32 位，且 `highest_mapped_address`
  保留高位。

## 4. 第 3 层：64 位 ObjC 运行时与最小 App

### 4.1 64 位 ObjC 运行时（`src/objc64.rs`）

独立的 64 位实现，不改 `src/objc/` 的 32 位 `id`/`Class`：

- `class_t`：`isa/superclass/cache/vtable/data` 五个 8 字节指针；`class_ro_t` 的
  `instanceSize`、`name`、`baseMethods` 按 64 位偏移读取。
- `method_list_t`：`entsize` 低 2 位是标志，实体大小必须是 24 字节
  （name/types/imp 各 8 字节）；不认识的布局直接报错，不猜测。
- `__objc_classlist` 解析：Fieldrunners arm64 解析到 545 个镜像类，加上 HLE 类与
  未知导入类 stub 后共 688 个；最小 App 为 2 个镜像类 + 36 个 HLE 类 = 38 个。
- 消息分发：`objc_object` 的 `isa` 必须是已知 class_t；沿 `superclass` 链查找，
  先查宿主 native 表，再查镜像 method list。找到 guest 方法时返回 `Dispatch64::Guest`
  和 `imp`，由调用方决定是否进入 guest；找到 native 方法时直接执行。
- 类引用符号：`_OBJC_CLASS_$_Foo` / `_OBJC_METACLASS_$_Foo` 由 dyld 直接写入真实
  class_t/metaclass 地址（`SymbolResolution::Address`），不再写 trampoline。
  这是 Fieldrunners 第一次 trace 中 `x0=0x5000003e0`（trampoline）与现在
  `x0=0x600000050`（真实类对象）的差别。Fieldrunners 6876 个绑定里有 4818 个是
  这种直接绑定。
- 装载顺序修正：先解析 `__objc_classlist` 建立类对象，再执行 dyld bind，最后
  `refresh_superclasses()` 从已绑定的 `class_t.superclass` 回填继承链。若先 bind，
  `_OBJC_CLASS_$_Foo` 只能解析成 stub，镜像里的 classref 和 superclass 都会指向错误对象。
- 常量字符串：`___CFConstantStringClassReference` 解析为 `__NSCFConstantString`，
  否则每个 CFString 的 `isa` 都会是 trampoline，消息分发会报 unknown isa。
- 未知导入类变成继承 `NSObject` 的 stub，仍能响应 `alloc/new/init/release`，
  其余消息返回 nil；不会因为一个缺失的 UIKit 类在启动阶段直接崩溃。
- 核心 native 类：`NSObject`（alloc/new/init/release/retain/autorelease/dealloc/self/class，
  含类方法 `+class`/`+self`）、
  `NSAutoreleasePool`（drain）、`UIResponder`、`UIView`（initWithFrame:/addSubview:）、
  `UIWindow`（makeKeyAndVisible）、`UIApplication`（sharedApplication）、
  `__NSCFConstantString`（作为常量 CFString 的 isa）。
  UIKit 的效果只记录为 `HostEffect::{WindowCreated, WindowBecameVisible, SubviewAdded,
  ApplicationCreated}`，没有绘制、没有事件队列。

`objc_msgSendSuper2` 已实现并验证：x0 指向 `{receiver, class_defining_method}`，
查找从 defining class 的 superclass 开始；最小 App 的 `TouchView -initWithFrame:`
里 `[super initWithFrame:]` 会留下 `_objc_msgSendSuper2` trace。

已知限制：ivar/property/protocol/category、tagged pointer、arm64e PAC、弱引用、
autorelease 池的真实生命周期、类方法 super 调用都未实现。

### 4.2 HLE↔guest 调用桥（`src/arm64_session.rs`）

`Arm64Session` 是原型的宿主：加载一个 ARM64 镜像、绑定、跑 `main`，并在
`objc_msgSend` 上双向桥接。

- guest→HLE：与 32 位一致，stub 跳到 `svc #index; ret` trampoline，宿主按
  `dyld.symbol_for_svc(index)` 分发；HLE 返回后只改 `x0`，其余参数寄存器保持原样。
- HLE→guest：`call_guest(pc, args)` 按 Apple ARM64 ABI 设置 x0–x7，`x30` 指向
  `0xdead_0000_0000` 的哨兵页；`ret` 落到哨兵页执行 `svc #0xfffe`，宿主据此
  结束本次 guest 调用。进入前保存/恢复 x0–x30、SP、PC、PSTATE、FPCR/FPSR。
- 已接的 HLE 函数：`_objc_msgSend`、`_objc_alloc`、`_objc_alloc_init`、
  `_objc_setProperty_nonatomic`、`_objc_autoreleasePoolPush/Pop`、`_UIApplicationMain`、
  C++ `__Znwm`/`__Znam`、C `_malloc`/`_free`/`__ZdlPv`。堆是 `0x8_0000_0000` 起的
  零填充 bump allocator，只分配不回收，足够原型启动使用。
- `objc_msgSend` 对 nil receiver 直接返回 0；否则 Flurry 的 C++ 析构函数会拿
  空 self 写 `+8`，在 null guard 上触发 MemoryError。
- `UIApplicationMain` 读取第 4 个参数（NSString 常量串，`cString` 在 +16 偏移），
  用 `+[UIApplication sharedApplication]` 建 app，`+alloc`/`-init` 建 delegate，
  再发 `application:didFinishLaunchingWithOptions:`；delegate 为空时读取
  `Info.plist` 的 `NSMainNibFile`，按 nib 连接实例化 delegate/window/glView 并调用
  旧式 `applicationDidFinishLaunching:`。真实 App 的 `UIApplicationMain` 不返回；
  原型在 HLE 返回后把 `app_running` 置位，`run_until_return` 直接结束本次调用，
  避免 `main` 落入静态析构函数。

嵌套 guest 调用现在会保存/恢复 x0–x30、SP、PC、PSTATE、FPCR/FPSR 以及
v0–v31（SIMD/FP 寄存器）。这是 Fieldrunners 的 `CGRect`/`CGFloat` 返回和
`EAGLView createFramebuffer` 浮点路径能继续跑的前提。ABI 仍未覆盖栈上传参、
结构体按值返回和变参 ABI 的完整规则。

### 4.3 自建最小 iOS 11 ARM64 App

源码在 `tests/arm64_app/`，`build.sh` 用 Xcode 27.2 的 iPhoneOS SDK、`-arch arm64`、
`-miphoneos-version-min=11.0`、`-fno-objc-arc` 构建，并加 `-Wl,-no_fixup_chains`
（dyld 层目前只认 `LC_DYLD_INFO_ONLY`，不认 `LC_DYLD_CHAINED_FIXUPS`）。

App 只做三件事：

1. `main` 里 `@autoreleasepool` + `UIApplicationMain(..., @"AppDelegate")`；
2. `AppDelegate` 在 `application:didFinishLaunchingWithOptions:` 里创建
   `UIWindow`、`TouchView`，`addSubview:`，`makeKeyAndVisible`；
3. `TouchView` 实现 `touchesBegan:withEvent:`，把 `touchCount` 加一。

运行结果（macOS 宿主机，单测 `arm64_session::tests::minimal_arm64_ios11_app_launches_and_handles_touch`）：

```
objc_classes: 9
main_result: 0
window_visible: true
subviews: 1
touch_count: 1
```

`trace` 里能看到 `_objc_autoreleasePoolPush`、`_UIApplicationMain`、`_objc_alloc`、
多次 `_objc_msgSend`、`_objc_setProperty_nonatomic`、`_objc_autoreleasePoolPop`，
最后 `main returned 0`；触摸通过 guest 的 `touchesBegan:withEvent:` 进入，
`touchCount` getter 返回 1。最小 App 的窗口仍只是宿主侧对象和标志位，没有窗口系统
像素输出；Fieldrunners 的标题页像素来自新增的软件 GLES 光栅化层。因此这里只能算
“ARM64 原型通过”，不是通用 iOS 11 兼容。

### 4.4 Fieldrunners arm64 的真实进度

用 `Arm64Session::boot_app()` 启动 Fieldrunners 1.8.180368 的 `.app` 包
（自动取 arm64 切片、读取 `Info.plist` 与 `MainWindow.nib`）：

```
objc classes: 688
bound: 6876
direct bindings: 4818
unresolved: 0

Main nib delegate=AppController window=Some(19) view=Some(24)
Nib object 21 = AppController at 0x600002ca0
Nib object 19 = UIWindow at 0x600002cd0
Nib object 24 = EAGLView at 0x600002ce0
delegate applicationDidFinishLaunching: returned
main returned 0

report: window_visible=true, subviews=4
```

即：Mach-O 装载 → 6876 个绑定（4818 个直接类引用）→ 688 个 ObjC 类 →
`_main` 的 `+[NSAutoreleasePool alloc]`/`-init`/`-release` →
`UIApplicationMain` → `NSMainNibFile` 对象图（AppController / UIWindow / EAGLView）→
旧式 `applicationDidFinishLaunching:` 跑完。宿主侧窗口可见，`UIWindow` 上有 4 个
子视图；`main returned 0` 是原型在 `UIApplicationMain` 处停止 guest 的结果，
不是真实 App 返回。

#### 4.4.1 这次真正补上的 EAGL/ObjC 环节

- `NSMainNibFile` 的对象现在按 UIKit 的真实路径走 `initWithCoder:`，而不是只发
  `init`。Fieldrunners 的 `EAGLView initWithCoder:` 在这里创建 `EAGLContext`、
  调 `createFramebuffer`；如果只发 `init`，这一步会被整段跳过，`_openGlContext`
  永远是 nil。
- 因此补了 `objc_msgSendSuper2`：`EAGLView` 的 `[super initWithCoder:]` 需要它。
  实现细节见 4.1。
- `EAGLContext` 的 `initWithAPI:`、`+setCurrentContext:`、`+currentContext`、
  `-renderbufferStorage:fromDrawable:`、`-presentRenderbuffer:` 由 `objc64` 承接；
  `CAEAGLLayer` 的 `setOpaque:`/`setDrawableProperties:`/`bounds`/`frame`/
  `contentScaleFactor` 等返回固定 320×480 的宿主模型。
- `UIView -layer` 按视图缓存并分配 `CAEAGLLayer`；`UIScreen +mainScreen`、
  `NSTimer +scheduledTimer...`、`NSThread +sleepForTimeInterval:` 也已有最小实现。
- `src/gles64.rs` 是录制型 GLES 1.1 层：分配/绑定 renderbuffer、framebuffer、
  texture、buffer 名字，记录 `glGetIntegerv`/`glGetString`/`glDrawArrays`/
  `glDrawElements`；它**不做光栅化**，也不产生像素。`first_draw` 只在看到
  `glDrawArrays` 或 `glDrawElements` 时设置。

#### 4.4.2 当前结果（第一帧）

同一 `boot_app` 测试再跑一帧（`render_one_frame()` 手动触发 `updateView`，
不是真实 `NSTimer` 帧循环）：

```
main returned 0
first_draw: Some("glDrawArrays(mode=0x5, first=0, count=4)")
report: SessionReport {
  entry_point: 0x1000070f8,
  segments: 3, sections: 34,
  bound: 6876, direct_bindings: 4818, unresolved: 0,
  objc_classes: 688,
  main_result: 0,
  window_visible: true, subviews: 4,
  gl_calls: 108, first_draw: Some(...), eagl_presents: 2,
  missing_selectors: []
}
```

`glDrawArrays(mode=0x5, first=0, count=4)` 是一个 4 顶点三角形扇（整屏 quad），
说明表单装载和 `UserInterface renderWithElapsedTime:` 已经能提交顶点；但
`src/gles64.rs` 不做光栅化，所以看不到像素。它可能是标题/载入画面的一部分，
目前不能据此宣称“已到菜单”或“已到玩法”。`missing_selectors` 为空表示当前调用链
遇到的 selector 都至少有一个宿主实现或 stub 承接；这不等于这些方法语义完整，很多
stub 仍返回 nil。

#### 4.4.3 Foundation 对象模型（本轮补上的部分）

64 位 ObjC 运行时不再把所有 Foundation 消息都丢给 stub。`src/objc64.rs`
新增了以下宿主类/方法（只覆盖真实调用链用到的子集）：

- `NSString` / `__NSCFConstantString`：`stringWithUTF8String:`、`stringWithFormat:`、
  `initWithFormat:`、`initWithBytes:length:encoding:`、`length`、`UTF8String`/
  `cString`/`cStringUsingEncoding:`、`isEqualToString:`、`hasPrefix:`/`hasSuffix:`、
  `componentsSeparatedByString:`、`compare:`/`compare:options:`、
  `stringByAppendingPathComponent:`、`stringByAppendingString:`、
  `stringByReplacingOccurrencesOfString:withString:`、`copy`/`mutableCopy`、
  `dataUsingEncoding:`、`hash`、`intValue`/`integerValue`/`longLongValue`/
  `unsignedIntValue`、`description`。
- `NSNumber`：`numberWithBool:`、`numberWithUnsignedLongLong:`、`numberWithInteger:`
  等构造，`boolValue`、`unsignedLongLongValue`、`intValue`/`integerValue`、
  `initWithBool:`、`description`。
- `NSDictionary` / `NSMutableDictionary`：`dictionaryWithObjectsAndKeys:`、
  `dictionary`、`dictionaryWithContentsOfFile:`、`dictionaryWithCapacity:`、
  `initWithCapacity:`、`initWithDictionary:`、`objectForKey:`/`valueForKey:`/
  `objectForKeyedSubscript:`、`setObject:forKey:`、`allKeys`、`count`、
  `removeAllObjects`、`mutableCopy`、`objectEnumerator`、`keyEnumerator`、
  `countByEnumeratingWithState:objects:count:`、`resourceId`。
- `NSArray` / `NSMutableArray`：`array`、`arrayWithObjects:`、`addObject:`、
  `objectAtIndex:`、`count`、`removeAllObjects`、`initWithCapacity:`、`mutableCopy`、
  `makeObjectsPerformSelector:`、`objectEnumerator`、`containsObject:`、
  `countByEnumeratingWithState:objects:count:`、`resourceId`。
- `NSEnumerator`：`nextObject`；枚举器保存对象数组和当前索引。
- `NSBundle`：`mainBundle`、`bundleWithPath:`、`bundlePath`、`resourcePath`、
  `pathForResource:ofType:` / `...inDirectory:`、`infoDictionary`、
  `loadNibNamed:owner:options:`（返回空数组，尚未真正装载第二个 nib）。
- `NSUserDefaults`：`standardUserDefaults`、`stringForKey:`、`objectForKey:`、
  `boolForKey:`/`integerForKey:`/`floatForKey:`、`setObject:forKey:`、
  `setInteger:forKey:`、`setBool:forKey:`、`registerDefaults:`、`synchronize`。
- `NSFileManager`：`defaultManager`、`fileExistsAtPath:`、`contentsAtPath:`、
  `createFileAtPath:contents:attributes:`。
- `NSURL`：`fileURLWithPath:`、`URLWithString:`、`path`、`absoluteString`、`host`。
- `NSDate` / `NSLocale` / `NSData` / `NSMutableData` / `NSNotificationCenter` /
  `UIDevice`：`date`/`timeIntervalSince1970`、`currentLocale`/`localeIdentifier`、
  `data`/`dataWithData:`/`dataWithContentsOfFile:`/`dataWithContentsOfURL:options:error:`/
  `initWithData:`/`length`/`bytes`/`getBytes:length:`/`writeToFile:atomically:`、
  `defaultCenter`/`addObserver:...`/`postNotificationName:object:userInfo:`、
  `currentDevice`/`systemVersion`/`model`/`systemName`。
- `NSKeyedArchiver` / `NSKeyedUnarchiver` / `NSNull`：空归档/空字典、单例。
- `NSError`：`errorWithDomain:code:userInfo:`、`domain`/`code`/`userInfo`（空实现）；
  `UIUserNotificationSettings`：`settingsForTypes:categories:`（空实现）。
- `UINavigationController`：`initWithRootViewController:`、
  `initWithNavigationBarClass:toolbarClass:`、`pushViewController:animated:`、
  `setNavigationBarHidden:animated:`、`navigationBar`（最小实现）。
- `UIViewController`：`view`/`setView:`、`initWithNibName:bundle:`；
  `UIApplication`：`delegate`、`keyWindow`、`windows`、状态栏相关 setter；
  `UIWindow`：`setRootViewController:`、`rootViewController`。

`performSelector:` 现在不是简单返回 nil：`src/arm64_session.rs` 会读取参数里的
SEL，按正常方法查找执行；目标是 guest 方法时通过 `call_guest` 进入 guest，目标
是 native 方法时直接调用。这修掉了 Fieldrunners 最后一个未识别 selector，但仍只是
单参数形式，`performSelector:withObject:`、延迟执行和 run loop 语义未实现。

这不是完整 Foundation：`NSString` 只实现了 `%@`/`%d`/`%s` 等少量格式；
`NSData` 现在保存真实字节并支持文件读取，但 `bytes` 返回的是缓存到 ObjC arena 的
副本；`NSDictionary`/`NSArray` 的 `removeObjectForKey:` 仍是写 0 的临时语义；
`NSURL` 的 host 解析只按 `scheme://host/path`；快速枚举只支持对象数组/键数组，
不处理并发修改和 `mutationsPtr` 的真实语义。这些都被记录为下一轮要补的语义，
而不是假装已经兼容。

#### 4.4.4 AudioToolbox 64 位 shim

Fieldrunners 的启动路径会打开音频并分配 `AudioQueueBuffer`。一开始所有
`_Audio*` HLE 都按“未知函数返回 0”处理，guest 把未初始化的 out-parameter 当成
成功，随后在 `ldr x6,[x8,#8]` 上读 `0x8`，`MemoryError`：

```
bus_read fault at 0x8
blocked: Guest -[initWithCoder:] ... -> Guest -[updateWithElapsedTime:] ...
```

修复分两步：

1. `_AudioQueueNewOutput` 在 x6 的 out 指针写入一个 guest 侧 dummy queue；
   `_AudioQueueAllocateBuffer` 在 x2 的 out 指针写入一个 0x40 字节的
   `AudioQueueBuffer`，含容量、`mAudioData` 指针和清零的 packet description 字段。
   这样 guest 至少拿到非空 buffer，不会在 `[x8+8]` 上解空指针。
2. `_AudioFileReadPackets` 和其余 `_Audio*` 返回失败（`u64::MAX`），让游戏走
   无音频/错误路径；不伪造音频数据。当前 ARM64 路径没有真实 AudioToolbox 后端，
   所以这是有意的“实验性无声”行为，音频不在本轮验收范围内。

修复后同一个测试完成 `AudioQueueAllocateBuffer` → 表单装载 →
`UserInterface renderWithElapsedTime:` → `first_draw=Some(...)`。这说明 shim 的作用
只是让不依赖音频的 UI 路径继续，并不代表音频已经可用。

### 4.5 启动链上实际踩到的失败与修复

按出现顺序记录，便于中断后继续：

| 失败日志 | 原因 | 修复 |
| --- | --- | --- |
| `Object at ... has unknown isa 0x500000538`（Flurry `setApiKey:` 内） | 常量 CFString 的 isa 是 `___CFConstantStringClassReference`，被绑定成 trampoline；镜像 classref 也在类解析前绑定 | 先解析 `__objc_classlist` 再 bind；`___CFConstantStringClassReference` 解析为 `__NSCFConstantString` |
| `unrecognized selector +new on ... (FlurryGlobalVariableStorage)` | `NSObject` 只有 `-init`，没有 `+new`；镜像类的 superclass 指针在 bind 前为 0 | 增加 `+new`；bind 后 `refresh_superclasses()` 回填继承链 |
| `unrecognized selector +class on ... (FlurrySession)` | `+class`/`+self` 只注册为实例方法 | `NSObject` 同时注册类方法 `+class`/`+self`；stub 类继承 `NSObject` |
| `A64 write64 fault at 0x0`，随后 `MemoryError` | C++ `__Znwm` 未实现，返回 0；Flurry 在空指针 `+8` 上 memset/写字段 | `__Znwm`/`__Znam`/`_malloc` 走 `0x8_0000_0000` 起的零填充 bump heap |
| `main` 返回后 `MemoryError`（静态析构拿到空 self） | 原型的 `UIApplicationMain` 直接返回，`main` 继续执行 C++ 全局析构 | `UIApplicationMain` 完成后置 `stop_after_ui_main`，只停止当前 guest 调用一次，不落析构 |
| GL 调用只有 47 个、`currentContext` 返回 0、没有 `presentRenderbuffer:` | Nib 对象只发 `init`，`EAGLView initWithCoder:` 从未执行，`_openGlContext` 为 nil | `instantiate_nib_object` 优先发 `initWithCoder:`；`NSObject` 提供 native `initWithCoder:` 兜底 |
| `EAGLView initWithCoder:` 里 `[super initWithCoder:]` 无法分发 | 64 位路径缺少 `objc_msgSendSuper2` | 实现 `objc_msgSendSuper2`；x0 解 `{receiver, defining_class}`，从 defining class 的 superclass 开始查找 |
| `bus_read fault at 0x8`，随后 `MemoryError` | 所有 `_Audio*` 按未知函数返回 0，`AudioQueueAllocateBuffer` 没写 out buffer；guest 读到空 packet description | `AudioQueueNewOutput`/`AudioQueueAllocateBuffer` 写 dummy 对象；`AudioFileReadPackets` 及其余音频函数返回失败 |
| Foundation selector 从 `+dictionaryWithObjectsAndKeys:` 变成 `-objectEnumerator` / `-countByEnumeratingWithState:...` | 第一批 Foundation 对象模型已生效，表单装载进入集合枚举/数据加载 | 增加 `NSEnumerator`、对象/键枚举、快速枚举；14/13 次缺失消失 |
| `-intValue`（28 次） | `NSString` 只有构造和比较，没有数字值解析 | 增加 `intValue`/`integerValue`/`longLongValue`/`unsignedIntValue` 的前缀整数解析 |
| `+errorWithDomain:code:userInfo:`、`+settingsForTypes:categories:`、`-resourceId`、`-initWithRootViewController:` | 只出现在 OpenFeint/通知/导航的次要路径 | 增加 `NSError`、`UIUserNotificationSettings`、`UINavigationController` 和字典 `resourceId` 的最小实现；缺失列表清空 |
| `-performSelector:`（1 次） | `NSObject` 没有实现，guest 传入的 SEL 未执行 | 在 `Arm64Session` 里解析 SEL 并按 native/guest 分流；单参数形式 |
| `+isSubclassOfClass:`（1 次） | `NativeMethod::IsSubclass` 已存在但未注册到 `NSObject` 类方法表 | 注册到 `NSObject`，Fieldrunners 不再报未识别 selector |

## 5. 测试与结果

| 命令 | 结果 |
| --- | --- |
| `cargo test --lib`（改动前基线） | 362 passed / 1 ignored |
| `cargo test --lib`（第 2 层完成时） | 380 passed / 3 ignored |
| `cargo test --lib`（本次最终） | **388 passed / 5 ignored** |
| 最小 App ignored 测试 | 通过：`objc_classes=38, main_result=0, window_visible=true, subviews=1, touch_count=1`；trace 含 `_objc_msgSendSuper2` |
| Fieldrunners `boot_app` ignored 测试 | 通过：688 类 / 6876 绑定 / 4818 直接 / 100 帧无 blocked / `gl_calls=10914` / `eagl_presents=101` / `first_draw=Some("glDrawArrays(mode=0x5, first=0, count=4)")` / `subviews=4` |
| `cargo test --lib objc64` | 5 passed（含新增 Foundation 字符串/字典测试） |
| `cargo test --lib mach_o::segment_tests` | 12 passed |
| `cargo test --lib cpu::arm64` | 4 passed |
| `cargo test --lib mem64` | 3 passed |
| `cargo test --lib mach_o64` | 3 passed + 1 ignored |
| `cargo test --lib dyld64` | 4 passed + 1 ignored |
| `cargo fmt --check` | 通过（只格式化了本轮新增/修改的 Rust 文件） |
| `./dev-scripts/lint.sh` | 仅剩 `src/audio.rs:716` 注释超长（用户既有未提交改动，非本轮引入） |
| `./dev-scripts/format.sh` | 本机没有 `clang-format`，C/C++ 部分未执行 |

需要环境变量的 ignored 测试：

```bash
POMEHLE_ARM64_EXPERIMENTAL=1   POMEHLE_ARM64_SAMPLE=/tmp/fr_arm64   cargo test --lib dyld64::tests::real_arm64_sample_binds_and_reports_first_calls -- --ignored --nocapture

POMEHLE_ARM64_EXPERIMENTAL=1   POMEHLE_ARM64_APP=tests/arm64_app/build/TestApp.app/TestApp   cargo test --lib arm64_session::tests::minimal_arm64_ios11_app_launches_and_handles_touch -- --ignored --nocapture

POMEHLE_ARM64_EXPERIMENTAL=1   POMEHLE_ARM64_APP_BUNDLE=/tmp/fr_inspect/Payload/Fieldrunners.app   cargo test --lib game_tests::real_arm64_game_reports_first_blocker -- --ignored --nocapture

# 也可以只给 thin 切片，但这样没有 Info.plist，只能测到 UIApplicationMain 入口
POMEHLE_ARM64_EXPERIMENTAL=1   POMEHLE_ARM64_GAME=/tmp/fr_arm64   cargo test --lib game_tests::real_arm64_game_reports_first_blocker -- --ignored --nocapture
```

### 5.1 32 位回归（本轮复测）

- 单元测试：388 passed / 5 ignored，32 位相关用例全部通过。
- macOS 本机（debug 构建，仓库根目录）运行 Fieldrunners 的 armv7 切片：
  8 秒后硬杀（`kill -9`，避免 SIGTERM 被 GUI 捕获后进程不退出），日志 298 行，
  出现 `First glDrawArrays`，没有 panic；只有既有 OpenFeint 空实现提示。
  最近的最终日志 `/tmp/fr32_arm64work.log`。
- 同一构建运行 ARMv6 样本 Texas Hold'em 1.1（`HoldEm.app`）：8 秒后硬杀，
  出现 `First glDrawArrays`，没有 panic。最近的最终日志 `/tmp/th32_arm64work.log`。
- 说明：如果在 Fieldrunners 32 位路径上持续跑数分钟，会命中既有的
  `src/frameworks/foundation/ns_scanner.rs:159` 的 `scanHexInt` 断言
  （`tmp` 以 `0x` 开头）；该文件本轮没有改动，属于长跑才暴露的既有问题，
  不影响上面的 8 秒启动/首绘回归。长跑日志 `/tmp/fr32_regress3.log`。

## 6. 未完成与下一阻塞

1. **真实帧循环与 UIKit 事件（当前第一阻塞）**：`render_one_frame()` 仍是手动钩子；
   `NSTimer` 只返回对象、不触发 `updateView`，没有 CADisplayLink/run loop；
   触摸只接到宿主侧 `HostEffect` 模型，没有 CALayer 命中测试，也没有把游戏触摸
   真正送进 `touchesBegan:withEvent:`。因此 Fieldrunners 只验证到标题页/主菜单 UI，
   还没有验证菜单切换或实际玩法。
2. **标题页背景层/纹理效果**：当前 `frame0.png` 能显示标题 Logo、UI 边框和 PLAY/
   RESUME/HELP/SCORES/MORE 按钮；中央背景是白色，尚未确认是游戏本来就用了额外的
   模糊/背景层，还是纹理混合/UV 仍不完整。`frame100.png` 变灰是游戏后续清屏/转场
   的结果，不能当作玩法画面证据。
3. **完整 ARM64 ABI**：已补浮点参数 v0–v7 转发、浮点/聚合返回值 v0–v3 保留、
   `floatValue`/`doubleValue` 返回，但变参 ABI、栈上传参、结构体按值返回、
   ivar/property、tagged pointer、arm64e PAC 仍未覆盖。
4. **dyld 覆盖**：`LC_DYLD_CHAINED_FIXUPS` 未支持；rebase 只在 slide=0 的真实样本
   上跑过，slide≠0 需要专门构造测试；arm64e 明确拒绝。
5. **接入启动流程**：`Arm64Session` 目前只在测试里使用，`environment`/bundle
   启动流程没有 ARM64 分支；实验功能有一个默认关闭的环境变量 gate
   （`POMEHLE_ARM64_EXPERIMENTAL=1`），但没有用户界面或 CLI 入口。
   接入时需要先确定“双架构包默认选 32 位”的记录方式。
6. **剩余 Foundation/UIKit selector**：Fieldrunners 报告仍有
   `-setDouble:forKey:`（4 次）、`+dateWithTimeIntervalSince1970:`（1 次）、
   `-doubleForKey:`（1 次）、`-timeIntervalSinceDate:`（1 次）；不影响当前标题页，
   但会影响存档/计时/部分 UI 路径。
7. **设备实测**：本轮所有 ARM64 结果都在 macOS 宿主机上；Android 真机未安装
   新的 ARM64 测试包（32 位回归也未上真机，只在本机冒烟）。

## 6.1 本轮新增的关键修复（2026-12-11）

- `src/gles64.rs`：接入 `glFrustumf`；矩阵乘法和顶点变换改为 **OpenGL 列主序**；
  软件光栅化真正写 framebuffer，并能导出 PNG。此前帧全透明/全白的直接原因有两个：
  `glFrustumf` 未实现导致投影是单位阵，以及矩阵按行主序解释导致平移/缩放错位。
- `src/arm64_session.rs`：
  - `objc_msgSend` 现在把 **v0–v7 浮点参数**转发给 guest 方法；`call_guest`
    在恢复寄存器后保留 **v0–v3 浮点/聚合返回值**。这修好了
    `-[EAGLView _screenDimensions]` 返回 CGSize 被丢掉、表单 scale 变成 0 的问题。
  - `_screenDimensions` 对 `EAGLView` 返回真实 drawable 尺寸。
  - `_CGContextDrawImage` 的 CGImage 参数从错误的 x2 改为 **x1**
    （CGRect 占 d0–d3，image 是下一个整型参数）。
- `src/objc64.rs`：`NSString`/`NSNumber` 增加 `floatValue`、`doubleValue`；
  `floatValue`/`doubleValue` 的返回值写入 v0，而不是只写 x0。

## 6.2 本轮验证命令与证据

```bash
export PATH="/opt/homebrew/bin:$HOME/.rustup/toolchains/stable-aarch64-apple-darwin/bin:$PATH"
cd /Users/wesley/Documents/PomeHLE

cargo test --lib
cargo fmt --check

POMEHLE_ARM64_EXPERIMENTAL=1 POMEHLE_ARM64_APP=tests/arm64_app/build/TestApp.app/TestApp \
  cargo test --lib arm64_session::tests::minimal_arm64_ios11_app_launches_and_handles_touch -- --ignored --nocapture

POMEHLE_ARM64_EXPERIMENTAL=1 POMEHLE_ARM64_APP_BUNDLE=/tmp/fr_inspect/Payload/Fieldrunners.app \
  cargo test --lib game_tests::real_arm64_game_reports_first_blocker -- --ignored --nocapture
```

关键输出：

```
minimal app: objc_classes=38 main_result=0 window_visible=true subviews=1 touch_count=1
Fieldrunners: bound=6876 direct_bindings=4818 unresolved=0 objc_classes=688
              window_visible=true subviews=4 eagl_presents=101
              gl_calls=10914 first_draw=Some("glDrawArrays(mode=0x5, first=0, count=4)")
              100 帧无 blocked
frame0.png: 320x480，31458 种颜色，标题 Logo/边框/按钮可见
frame100.png: 320x480，灰色清屏/转场帧
```

证据文件：

- `dev-docs/arm64-evidence/frame0-title.png` — Fieldrunners arm64 标题页帧。
- `dev-docs/arm64-evidence/frame100-gray.png` — 第 100 帧，说明后续转场。
- `dev-docs/arm64-evidence/test-summary.txt` — 本轮测试命令的关键输出摘录。
- `/tmp/arm64_min_app_clean.log`、`/tmp/arm64_game_clean.log` — 完整 ignored 测试日志。
- `/tmp/fr32_arm64work.log`、`/tmp/th32_arm64work.log` — 32 位回归日志。

## 7. 复现命令

```bash
export PATH="/opt/homebrew/bin:$HOME/.rustup/toolchains/stable-aarch64-apple-darwin/bin:$PATH"
cd /Users/wesley/Documents/PomeHLE

# 最小 App：构建 + 端到端
tests/arm64_app/build.sh
POMEHLE_ARM64_EXPERIMENTAL=1   POMEHLE_ARM64_APP=tests/arm64_app/build/TestApp.app/TestApp   cargo test --lib arm64_session::tests::minimal_arm64_ios11_app_launches_and_handles_touch -- --ignored --nocapture

# 真实样本：完整 .app（Info.plist + MainWindow.nib + arm64 切片）
POMEHLE_ARM64_EXPERIMENTAL=1   POMEHLE_ARM64_APP_BUNDLE=/tmp/fr_inspect/Payload/Fieldrunners.app   cargo test --lib game_tests::real_arm64_game_reports_first_blocker -- --ignored --nocapture

# 只有 thin 切片时没有 Info.plist，只能测到 UIApplicationMain 入口
lipo -thin arm64 /tmp/fr_inspect/Payload/Fieldrunners.app/Fieldrunners -output /tmp/fr_arm64
POMEHLE_ARM64_EXPERIMENTAL=1   POMEHLE_ARM64_GAME=/tmp/fr_arm64   cargo test --lib game_tests::real_arm64_game_reports_first_blocker -- --ignored --nocapture

# 32 位回归（macOS，仓库根目录；8 秒后 kill -9，因为 GUI 会接住 SIGTERM）
cargo build
(./target/debug/PomeHLE /tmp/fr_inspect/Payload/Fieldrunners.app > /tmp/fr32.log 2>&1 & pid=$!; sleep 8; kill -9 $pid; wait $pid 2>/dev/null || true)
(./target/debug/PomeHLE /tmp/th_inspect/Payload/HoldEm.app > /tmp/th32.log 2>&1 & pid=$!; sleep 8; kill -9 $pid; wait $pid 2>/dev/null || true)
grep "First glDrawArrays" /tmp/fr32.log /tmp/th32.log
```
## 8. 2026-12-11 交互里程碑：真实窗口 PLAY → 地图选择

本轮只验收 **Fieldrunners 1.8.180368 arm64 冷启动 → 可交互标题页 → 真实窗口鼠标事件点 PLAY → 地图选择页**。
GameHUD 白屏和放塔不在本轮范围内；地图能选不等于可玩。

### 8.1 本轮代码

- `src/arm64_window.rs`：默认关闭的 macOS 实验窗口。只有
  `POMEHLE_ARM64_EXPERIMENTAL=1` 且 `POMEHLE_ARM64_WINDOW=1` 才进入；普通启动、
  双架构包的默认 ARMv7 选择完全不变。窗口每 16 ms 调 `session.tick()`，把
  SDL 的 down/move/up 转给 `Arm64Session::dispatch_touch`，再把软件 framebuffer
  上传到窗口。
- 新增 `last_good_frame: Option<Vec<u8>>`：当前 framebuffer 只有一种颜色时，
  复用上一张真正有像素的帧再呈现。**这是窗口从灰屏变成可交互标题页的关键改动**，
  不是测试 hook，不读写 guest 字段，也不强制切换表单。
- `src/arm64_session.rs`：新增严格回归
  `game_tests::arm64_fieldrunners_strict_cold_start_reaches_map_selection`，
  使用 `boot_app` + `run_main` + 正式 `tick`/`dispatch_touch`；隔离 docs 目录，
  启动失败、帧循环不前进、PLAY 后未进入下一状态都会失败。另保留旧的
  `arm64_fieldrunners_strict_interaction_reaches_game_hud` 作为历史诊断，
  其断言已过时，不作为本轮验收。
- `src/objc64.rs`：补了真实窗口链路实际缺的通用 HLE：
  `isKindOfClass:`、`stringByAppendingFormat:`、NSDate 的
  `dateWithTimeIntervalSinceNow:`/`dateWithTimeIntervalSince1970:` 和
  `timeIntervalSinceDate:`（当前返回近似值）。这些都不是 Fieldrunners 包名特判。

### 8.2 根因：此前的“active form 为空”是诊断读错

旧严格测试输出 `bg="" popup=""`，据此误判为 `UserInterface` 没有初始化。实际是
诊断函数把 NSString **对象地址**直接传给了 `read_cstr`。Objc64 的 NSString 布局是：

- `isa +0`
- C 字符串指针 `+16`
- 长度 `+24`

改用 `session.objc.read_string_object(&session.mem, pointer)` 后，冷启动真实状态是
`bg="title_screen" popup="fr2_upsell"`；点击 Cancel 后是
`bg="title_screen" popup=""`；点击 PLAY 后是
`bg="title_screen" popup="map_selection"`。`EAGLView._userInterface` 的偏移也从
错误的 `+40` 修正为 otool 证据支持的 `+24`。

窗口灰屏的第二个根因是**帧生命周期**：guest 在每次 `updateView` 开头清屏，只在
表单切换后的某一帧真正绘制；窗口按 60 fps 呈现时，绝大多数帧只是清屏后的单色
缓冲。严格测试的 `advance` 恰好采样到绘制帧，所以测试有颜色而窗口没有。
`last_good_frame` 解决的正是这个呈现差异。

保留帧策略的边界：guest 主动清屏时窗口会暂时保留上一张有效帧，可能掩盖真实的
转场/白屏。本轮只验收标题页和地图选择；GameHUD 白屏仍是实际阻塞，不能用该策略
当作已修复。

### 8.3 实际窗口验收结果

1. 冷启动约 90 秒后出现 `PomeHLE ARM64 (experimental)` 窗口；初始是 upsell 灰层，
   `forms=("title_screen","fr2_upsell","")`。
2. 宿主机鼠标事件（CGEvent 注入真实 SDL 窗口，非 guest 内部调用）点击 Cancel（guest 坐标约 `(94,432)`），窗口日志出现
   `onButtonReleaseCancel:withTouches:withEvent:`，`forms` 变为
   `("title_screen","","fr2_upsell")`，窗口显示完整标题页：
   FIELDUNNERS Logo、PLAY/RESUME/HELP/SCORES/MORE。
   截图：`dev-docs/arm64-evidence/arm64-window-title-2026-12-11.png`。
3. 宿主机鼠标事件点击 PLAY（guest 坐标约 `(37,432)`），日志出现
   `onButtonReleasePlay:withTouches:withEvent:`，加载
   `map_selection_wide.form`、`map_selection_dialog.jpg` 等资源；约 30 秒资源/
   表单初始化（窗口主循环短暂停顿，CPU 约 99%）后恢复，
   `colors=35614`、`forms=("title_screen","map_selection","")`，窗口显示
   Grasslands/Crossroads/Outlands/Crystal Caves 等地图页。
   截图：`dev-docs/arm64-evidence/arm64-window-map-selection-2026-12-11.png`。
4. 完整日志：`dev-docs/arm64-evidence/arm64-window-title-map-selection-2026-12-11.log`，
   含 `[sdl-mouse] down`、`onButtonRelease*`、`forms`、`timers` 与 framebuffer 颜色数。

标题页作为 background 保留、地图选择作为 popup 是游戏自身设计，不是状态没切换。

### 8.4 严格回归命令与结果

```bash
export PATH="/opt/homebrew/bin:$HOME/.rustup/toolchains/stable-aarch64-apple-darwin/bin:$PATH"
export CMAKE_POLICY_VERSION_MINIMUM=3.5
cd /Users/wesley/Documents/PomeHLE

cargo test --lib
# 388 passed; 0 failed; 8 ignored

POMEHLE_ARM64_EXPERIMENTAL=1 \
POMEHLE_ARM64_APP=tests/arm64_app/build/TestApp.app/TestApp \
cargo test --lib arm64_session::tests::minimal_arm64_ios11_app_launches_and_handles_touch -- --ignored --nocapture
# 1 passed; touchCount after one touch: 1

POMEHLE_ARM64_EXPERIMENTAL=1 \
POMEHLE_ARM64_APP_BUNDLE=/tmp/fr_inspect/Payload/Fieldrunners.app \
cargo test --lib game_tests::arm64_fieldrunners_strict_cold_start_reaches_map_selection -- --ignored --nocapture
# 1 passed; 76.72s
# map-selection after PLAY: bg="title_screen" popup="map_selection" colors=35614
```

严格测试截图：`dev-docs/arm64-evidence/arm64-strict-map-selection-2026-12-11.png`；日志 `dev-docs/arm64-evidence/arm64-strict-map-selection-2026-12-11.log`。

实验窗口启动（宿主机鼠标事件驱动真实 SDL 窗口，不使用测试时钟或 `render_one_frame()`）：

```bash
POMEHLE_ARM64_EXPERIMENTAL=1 \
POMEHLE_ARM64_WINDOW=1 \
POMEHLE_ARM64_WINDOW_TRACE=1 \
POMEHLE_ARM64_APP_BUNDLE=/tmp/fr_inspect/Payload/Fieldrunners.app \
target/debug/PomeHLE /tmp/fr_inspect/Payload/Fieldrunners.app
```

### 8.5 32 位回归

同一 `target/debug/PomeHLE`，不设置任何 ARM64 gate：

```bash
cargo build --bin PomeHLE
(target/debug/PomeHLE /tmp/fr_inspect/Payload/Fieldrunners.app > /tmp/fr32_after_window.log 2>&1 & echo $! > /tmp/fr32.pid)
sleep 15; screencapture -x /tmp/fr32_after_window.png; kill -9 $(cat /tmp/fr32.pid)
(target/debug/PomeHLE /tmp/th_inspect/Payload/HoldEm.app > /tmp/th32_after_window.log 2>&1 & echo $! > /tmp/th32.pid)
sleep 12; screencapture -x /tmp/th32_after_window.png; kill -9 $(cat /tmp/th32.pid)
```

结果：

- Fieldrunners（双架构包）：日志明确 `Loading armv7 slice for "Fieldrunners"`，
  默认仍走 ARMv7，标题页 Logo 和 PLAY/RESUME/HELP/SCORES/MORE 可见，无 panic。
  截图：`dev-docs/arm64-evidence/fieldrunners-armv7-title-2026-12-11.png`。
- HoldEm：日志明确 `Loading armv6 slice for "HoldEm"`，Texas Hold'em 标题和
  Single Player/Multiplayer/Settings/Statistics/Help 菜单可见，无 panic。
  截图：`dev-docs/arm64-evidence/holdem-armv6-menu-2026-12-11.png`。

### 8.6 第一个剩余阻塞

本轮目标停在**地图选择页**，已经通过真实窗口鼠标事件验收。再往下（选 Grasslands → Start →
GameHUD → 放塔）仍有此前记录的阻塞：GameHUD 世界画面白屏，`Map` 的可建造网格
`isValidBuildLocation:` 对测试范围全部返回 false，塔无法真正放下。本轮按用户要求
不修 GameHUD/放塔，也不把“能选地图”写成“已可玩”。下一轮应从 GameHUD 世界渲染和
Map 地形/可建造网格初始化入手，而不是继续改标题页或表单状态。

### 8.7 证据文件

- `dev-docs/arm64-evidence/arm64-window-title-2026-12-11.png` — 真实窗口标题页。
- `dev-docs/arm64-evidence/arm64-window-map-selection-2026-12-11.png` — 真实窗口地图选择页。
- `dev-docs/arm64-evidence/arm64-window-title-map-selection-2026-12-11.log` — 真实窗口鼠标事件完整日志。
- `dev-docs/arm64-evidence/arm64-strict-map-selection-2026-12-11.png` — 严格回归的地图页 framebuffer。
- `dev-docs/arm64-evidence/fieldrunners-armv7-title-2026-12-11.png` — 同包 ARMv7 回归。
- `dev-docs/arm64-evidence/holdem-armv6-menu-2026-12-11.png` — ARMv6 HoldEm 回归。
- `dev-docs/arm64-evidence/fieldrunners-strict-blocker.log` — **旧误报日志**，其中
  `bg=""` 来自 NSString 读取错误，已由 8.2 和最新严格测试推翻，仅保留作排查记录。

## 9. 2026-12-11 横屏修正（Fieldrunners 实际为横屏 App）

### 9.1 根因

此前 ARM64 实验窗口一直按 `320x480` 竖屏布局，但 Fieldrunners 的
`Info.plist` 声明的是横屏（`UIInterfaceOrientationLandscapeRight`，同时支持左右横屏）。
被写死或误报的四处共同造成“竖屏适配”：

1. `Gles64` 初始 framebuffer 固定为 `320x480`，`EaglRenderbufferStorage` 又把
   drawable 重置为 `320x480`。
2. `UIApplication statusBarOrientation` 固定返回 `0`，不是合法的
   `UIInterfaceOrientation`；`UIViewController shouldAutorotateToInterfaceOrientation:`
   被误映射到返回 0 的日期方法，等于拒绝横屏。
3. `present_arm64_frame` 对已经是逻辑横屏的 guest framebuffer 又做了一次
   `rotation_matrix()`，画面被旋转 90°。
4. `Window` 的鼠标坐标仍按旧竖屏旋转映射，横屏下点 PLAY 会落到别的按钮。

### 9.2 修复

- `bundle_orientation()` 同时返回设备方向、逻辑尺寸和 iOS
  `UIInterfaceOrientation`（3=左横，4=右横），从 `Info.plist` 的
  `UIInterfaceOrientation` / `UISupportedInterfaceOrientations` 读取，不按包名特判。
- ARM64 session 在 `set_screen_size()` 中调用 `Gles64::resize()`，把 guest
  framebuffer、viewport 和 `EAGL` drawable 一起切到 `480x320`；`EaglRenderbufferStorage`
  不再重置为竖屏。
- `statusBarOrientation` 返回实际方向，`shouldAutorotateToInterfaceOrientation:`
  返回 YES。
- ARM64 呈现只做 Y 翻转，不再叠加 `rotation_matrix()`；32 位路径保持原逻辑不变。
- ARM64 窗口启用 `set_ios8_coords(true)`，鼠标坐标直接落在旋转后的界面空间。
- `GL_MAX_TEXTURE_SIZE` 从 1024 提到 4096（地图 `grasslands.jpg` 为 1440x960）。

### 9.3 实际窗口验收

同一双架构 `.app`、隔离存档、真实 SDL 窗口和宿主机鼠标事件：

- 标题页：横屏、正向，`FIELDUNNERS` Logo 与 PLAY/RESUME/HELP/SCORES/MORE 可见。
- 点击 Cancel 关闭 `fr2_upsell`，点击 PLAY 后进入地图选择；Grasslands 等缩略图和
  LOCKED/BUY 标记正常显示。
- 点击 Grasslands（guest `105,111`）进入地图配置；点击 Start（guest `245,275`）后
  加载 `grasslands.map`、`grasslands.jpg` 和 HUD 资源，进入 `game_hud/loading`。
- 首局 HUD 已出现（暂停/设置/四类塔按钮/快进），但世界地图仍为黑色，
  `loading` popup 背景未绘制；尚未验证放塔和第一波推进。

证据：

- `dev-docs/arm64-evidence/fieldrunners-arm64-landscape-title-2026-12-11.png`
- `dev-docs/arm64-evidence/fieldrunners-arm64-landscape-map-selection-2026-12-11.png`
- `dev-docs/arm64-evidence/fieldrunners-arm64-landscape-map-config-2026-12-11.png`
- `dev-docs/arm64-evidence/fieldrunners-arm64-landscape-game-hud-2026-12-11.png`
- `dev-docs/arm64-evidence/fieldrunners-arm64-landscape-2026-12-11.log`

### 9.4 复现命令

```bash
export PATH="/opt/homebrew/bin:$HOME/.rustup/toolchains/stable-aarch64-apple-darwin/bin:$PATH"
export CMAKE_POLICY_VERSION_MINIMUM=3.5
cd /Users/wesley/Documents/PomeHLE
cargo build

POMEHLE_ARM64_EXPERIMENTAL=1 \
POMEHLE_ARM64_WINDOW=1 \
POMEHLE_ARM64_WINDOW_TRACE=1 \
POMEHLE_ARM64_APP_BUNDLE=/tmp/fr_inspect/Payload/Fieldrunners.app \
target/debug/PomeHLE /tmp/fr_inspect/Payload/Fieldrunners.app
```

窗口为 `480x352`（内容 `480x320`），guest 坐标与窗口内容坐标一一对应
（宿主机屏幕坐标 = 窗口左上角 + 标题栏 32 + guest 坐标）。地图选择页的
Grasslands 使用 guest `(105,111)`，地图配置 Start 使用 `(245,275)`。

### 9.5 测试状态

- `cargo test --lib`：392 passed / 0 failed / 8 ignored（含新增
  `gles64::tests::resize_switches_drawable_to_landscape`）。
- 最小 ARM64 iOS 11 App：1 passed，`touchCount after one touch: 1`。
- 同包 ARMv7 Fieldrunners：`Loading armv7 slice for "Fieldrunners"`，标题页正常。
- ARMv6 HoldEm：`Loading armv6 slice for "HoldEm"`，菜单正常。
- 严格冷启动回归（竖屏基线）仍通过：`1 passed; 79.06s`，
  `bg="title_screen" popup="map_selection" colors=78559`；本轮横屏验收以真实窗口
  截图和日志为准。

### 9.6 下一阻塞（已由第 10 节修复）

HUD 已进入，但世界地图全黑、`loading` popup 背景没有绘制。需要继续沿
`Map` 地形纹理/FBO 绘制和 `loading_dialog.png` 纹理绑定排查，而不是再调窗口方向；
在可见地图上完成真实拖拽放塔和第一波推进之前，不标记为“可玩”。

## 10. 2026-12-11 首局地图可见：GL 客户端颜色数组状态修复

### 10.1 先分流：不是 FBO 丢画面

在同一双架构 `.app`、隔离存档和真实 SDL 横屏窗口上复现到
`forms=("game_hud", "", "loading")`。`POMEHLE_ARM64_GLES_RECENT=1` 的每帧
诊断显示地图纹理 51 的 draw 一直存在：

```
51:1[0,0-480,320 a0.00]
[gles-target] tex=51 count=4 first_vertices=[[0,0],[480,0],[0,320],[480,320]]
first_colors=[[1,1,1,1], ...]        # 修复后
```

标题页 frame 0 也绑定 `framebuffer=2`，`fbos=2:4`；进入 `game_hud` 后每帧
`fbos=2:23`。因此 FBO 2 是 EAGL 主 framebuffer，不是未实现的离屏 FBO。
`glFramebufferRenderbuffer` 仍未记录附件、`glCheckFramebufferStatus` 仍固定
返回 COMPLETE，但本轮 trace 没有证明它们导致黑屏，故没有改 FBO 代码，也没有
加 FBO 回归。

结论：地图绘制已经提交，问题在提交后的顶点颜色/Alpha 状态，而不是地图未初始化。

### 10.2 根因：禁用的颜色数组仍被读取

`Gles64` 的 `glEnableClientState` / `glDisableClientState` 原先是 no-op，
`color_at()` 只要存在 `color_pointer` 就读取数组，不检查 `GL_COLOR_ARRAY`
是否启用。游戏在地图绘制前关闭颜色数组，但指针仍指向上一次绘制留下的数组；
该数组的 alpha 为 0，地图在混合阶段被整片丢弃。HUD 图标使用另一组颜色数据，
所以 HUD 仍可见。

这也解释了为什么标题页和地图选择页的部分背景此前缺失：同一类残留状态还会让
其他纹理 draw 读到错误的颜色数组。

### 10.3 修复

- `Gles64` 增加 `color_array_enabled`，只在
  `glEnableClientState(GL_COLOR_ARRAY)` / `glDisableClientState(GL_COLOR_ARRAY)`
  时改变。
- `color_at()` 在颜色数组禁用时返回 `current_color`，启用时才读
  `color_pointer`。
- 顶点和纹理坐标数组仍沿用原有指针行为，避免改变游戏实际依赖的提交方式。
- 没有按游戏名、Bundle ID 或 `Info.plist` 特判，也没有写 guest 内存或强制切表单。

单元测试：`gles64::tests::color_array_enable_controls_color_source`。

### 10.4 真实窗口验收

同一 `.app`、隔离存档、真实鼠标事件：

1. 冷启动标题页；Cancel 关闭 `fr2_upsell`。
2. PLAY（guest `117,280`）→ 地图选择。
3. Grasslands（guest `105,111`）→ 地图配置。
4. Start（guest `245,275`）→ 加载页 → 地图与 HUD。

证据：

- `dev-docs/arm64-evidence/fieldrunners-arm64-map-selection-final-2026-12-11.png`
- `dev-docs/arm64-evidence/fieldrunners-arm64-map-config-final-2026-12-11.png`
- `dev-docs/arm64-evidence/fieldrunners-arm64-first-game-loading-2026-12-11.png`
- `dev-docs/arm64-evidence/fieldrunners-arm64-first-game-map-visible-2026-12-11.png`
- `dev-docs/arm64-evidence/fieldrunners-arm64-first-game-map-visible-2026-12-11.log`

加载页退出后，地图与 HUD 连续 45 秒、120 秒保持可见；`forms` 的 popup 层为空，
`last=loading` 只是最后一次表单名，不能单独作为完成判据。以画面从加载页切到地图/
HUD、地图持续可见和 popup 为空判定本轮加载完成。地图上的第一波推进和放塔仍未验收。

### 10.5 测试与回归

- `cargo test --lib`：393 passed / 0 failed / 9 ignored。
- `gles64::tests::color_array_enable_controls_color_source`：通过。
- 严格首局地图回归：`arm64_fieldrunners_strict_start_draws_visible_map` 通过，
  `1 passed; 186.39s`，`form="game_hud" green_pixels=58753 colors=35556`，2 秒后仍为 `green_pixels=58753`。
  断言中心/全屏绿色地图像素数，而不是 `loading` 字符串或仅 HUD 表单名。
- 最小 ARM64 iOS 11 App：1 passed，`touchCount after one touch: 1`。
- 同包 ARMv7 Fieldrunners：`Loading armv7 slice`，`First glDrawArrays`，无 panic。
- ARMv6 HoldEm：`Loading armv6 slice`，`First glDrawArrays`，无 panic。
- 双架构包默认仍走 ARMv7；ARM64 仍需显式设置
  `POMEHLE_ARM64_EXPERIMENTAL=1` 和 `POMEHLE_ARM64_WINDOW=1`。

复现命令见 9.4。严格回归：

```bash
POMEHLE_ARM64_EXPERIMENTAL=1 \
POMEHLE_ARM64_APP_BUNDLE=/tmp/fr_inspect/Payload/Fieldrunners.app \
cargo test --lib arm64_session::game_tests::arm64_fieldrunners_strict_start_draws_visible_map \
  -- --ignored --nocapture
```

### 10.6 下一阻塞

地图已画出，但还不能称为“可玩”。下一步是在真实窗口里正常拖拽放下一座塔，
确认格子判定和塔的落点，然后观察第一波敌人是否由游戏自己的定时器推进；
在此之前不标记为可玩。

### 10.7 首局放塔：真实触摸已到 buildTower，卡在 `_isValidBuildLocation`

结论已按 2026-12-12 的反汇编和 probe 修正：`_selectedTowerTileGridIndex == -1`
不是阻塞，而是建塔模式的正常前置条件。`buildTower` 入口在
`0x1000e9714` 判断 `selected != -1` 才返回，等于 `-1` 才继续。

真实调用链已经打通：

- 第一座塔按钮中心在测试视图坐标 `(205,442)`，不是窗口横屏的 `(291,288)`。
- `touchesBegan` 到 `GameHudForm`，触发
  `onButtonPressBuildTower:withTouches:withEvent:`；它解析按钮名并把
  `_towerCursorIndex`（offset 476）设为 0。
- 按住拖出按钮后触发
  `onButtonExitBuildTower:withTouches:withEvent:`，再调用
  `buildTower:withTouches:withEvent:`。
- `buildTower` 在 `0x1000e97e8` 比较 `Player._resources` 和塔 `_cost`，通过后
  在 `0x1000e984c` 新建 Tower cursor 写到 `_towerCursor`（offset 168），并在
  `0x1000e98e4` 把触摸点换成 tile grid index，在 `0x1000e9a0c` 调
  `-[Map isValidBuildLocation:]`，结果写到 `_isValidBuildLocation`（offset 494）。

当前失败点在最后一步：probe 在完整视图坐标范围
`x=40..280`、`y=40..440`（步长 40）逐点“按下塔按钮 → 直接拖到该点 → 松手”，
共 96 次，`buildTower` 每次都创建 cursor，但 `isValidBuildLocation:` 始终返回
false。`touchesEnded` 在 `0x1000ed9f0` 检查 cursor、`0x1000ed9fc` 检查 valid；
valid 为 0 时跳到 `0x1000edb18` 的非法分支，释放 cursor、把
`_towerCursorIndex` 和 `_selectedTowerTileGridIndex` 都置 -1，所以没有
`buyTower:`、金币不变、地图无塔。

拖拽移动本身也没有修正 valid：`GameHudForm touchesMoved` 开头在
`0x1000ed390` 读 `_modifyTowerMenu._trackParentPos`（offset 232）；为 false 直接
返回。`buildTower` 设置的是 `_buildTowerMenu._trackParentPos`（offset 224）。
本作这两个对象分别叫 `BuildParent` 和 `ModifyTower`（probe 已读 `_name`），
不是同一个 button，所以移动阶段不会重算格子。

当前不应做：写 guest 字段强行置 valid、强制 `_selectedTowerTileGridIndex`、
直接调 `buyTower:`、按包名特判或延长等待。下一步要查清 iOS 上拖拽建塔时
由哪个通用 button/touch 分发更新 `buildTower` 的 exit 位置或
`_modifyTowerMenu._trackParentPos`，再补共享逻辑。

本轮 probe 关键日志：

```text
buildMenu=0x6002c7b20 name=Some("BuildParent")
modifyMenu=0x6002e6c00 name=Some("ModifyTower")
before drag resources=15
placed=None
resources 15 -> 15; towers at []
```

`resources=15` 是 Player 的 16 位 `_resources` 实际值（`set_resources:` 参数低
16 位为 0xf），不是诊断读错；这轮不把它当作唯一阻塞，因为 `buildTower` 已越过
资源比较并创建了 cursor。

证据：

- `dev-docs/arm64-evidence/fieldrunners-arm64-tower-blocked-2026-12-12.png`
- `dev-docs/arm64-evidence/fieldrunners-arm64-tower-blocked-2026-12-12.log`
- `dev-docs/arm64-evidence/fieldrunners-arm64-tower-probe-2026-12-12.log`

本轮实际执行：

- `cargo test --lib`：通过（见 §10.8 的最终数字）。
- `arm64_fieldrunners_strict_start_draws_visible_map`：通过。
- `arm64_fieldrunners_tower_drag_probe`：每次都到 `buildTower`，96 个候选落点
  valid 均为 false，`placed=None`。
- 最小 ARM64 App、同包 ARMv7 Fieldrunners、ARMv6 HoldEm：未在本轮改动核心
  渲染/启动链；最终复测结果见 §10.8。

金币数字仍因 `drawInRect:withFont:lineBreakMode:alignment:` 未实现而不显示；
本轮不处理。放塔、扣金币、第一波推进和非法落点均未验收，不能称为可玩。

## 11. 2026-12-12 放塔阻塞复测与诊断收口

本轮没有改 CPU、Mach-O、dyld、ObjC 启动链，也没有改地图/HUD 渲染。唯一改动是
`arm64_fieldrunners_tower_drag_probe` 的诊断逻辑，以及把 verbose touch 日志收到
`POMEHLE_ARM64_TOUCH_TRACE=1` 后面；正常实验窗口不输出这些日志。

最终实际执行：

- `cargo test --lib`：`398 passed; 0 failed; 10 ignored`。
- `cargo fmt --check`：通过。
- `arm64_fieldrunners_strict_start_draws_visible_map`：通过，`164.92s`，
  `green_pixels=58753`，2 秒后仍为 `58753`。
- `minimal_arm64_ios11_app_launches_and_handles_touch`：通过，
  `window_visible: true`，`touchCount after one touch: 1`。
- `arm64_fieldrunners_tower_drag_probe`：到 `buildTower`，96 个候选落点
  `isValidBuildLocation` 全为 false，`placed=None`；金币 15 → 15，塔列表为空。
- 同包 ARMv7 Fieldrunners、ARMv6 HoldEm 本轮没有重跑真机/窗口启动；它们不在
  ARM64 分支上，且本轮未改共享 32 位代码。上一次运行仍为
  `Loading armv7/armv6 slice`、`First glDrawArrays`、无 panic，不能把“未重跑”
  写成“本轮通过”。

复现：

```bash
export PATH="/opt/homebrew/bin:$HOME/.rustup/toolchains/stable-aarch64-apple-darwin/bin:$PATH"
export CMAKE_POLICY_VERSION_MINIMUM=3.5
POMEHLE_ARM64_APP_BUNDLE=/tmp/fr_inspect/Payload/Fieldrunners.app \
  cargo test --lib arm64_fieldrunners_tower_drag_probe -- --ignored --nocapture
```

当前结论：首局地图和 HUD 已可见，真实触摸能启动建塔并创建 cursor，但
`isValidBuildLocation:` 在测试覆盖的所有视图坐标都返回 false，松手走非法分支。
在查清这个判定和拖拽移动重算路径前，不把本轮写成“可放塔”或“可玩”。
