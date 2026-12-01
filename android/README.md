# Beayy · Android（Android 13 起）

手机端：**记录**（用了哪个 app、多久、屏幕亮灭）、**阅读**（看电脑同步过来的记录和总结）、**同步**（坚果云 WebDAV，加密）。
界面和电脑是同一套 `ui/`，取数走同一套 Rust 代码（`mobile/`），不另写一套。

## 打包

    pwsh -File android\build.ps1                  # 出 arm64 的 apk（绝大多数手机）
    pwsh -File android\build.ps1 -Abi x86_64      # 给模拟器
    pwsh -File android\build.ps1 -Install         # 打完直接用 adb 装到连着的手机

第一次要先装工具链（约 2 GB，全在 D 盘 `D:\Private\Program\android-sdk`）：

    pwsh -File tools\android_setup.ps1

产物：`android/build/Beayy-<版本>-android-<abi>.apk`。

不走 Gradle：直接用 SDK 自带的 aapt2 / javac / d8 / apksigner 拼 apk。好处是这台机器上不用再拉一整套
Gradle + AGP，坏处是没有 IDE 一键跑；要改界面直接改 `ui/`，重新打包即可。

## 装到手机

1. 手机上：设置 → 关于手机 → 连点「版本号」7 次开开发者选项 → 打开「USB 调试」，插上数据线。
2. 电脑上：`pwsh -File android\build.ps1 -Install`（或者把 apk 拷到手机点开装，允许「安装未知来源应用」）。
3. 首次打开会提示两件事：
   - **通知权限**（Android 13 起要手动给）：不给也能记录，但那条常驻通知不显示，后台容易被系统掐。
   - **使用情况访问**（设置 → 特殊应用权限 → 使用情况访问 → Beayy）：不给就读不到「用了哪个 app」。
4. 设置 → 连接 → 坚果云：填邮箱 + 应用密码 + **数据密钥**（密钥在电脑版 设置 → 连接 → 同步里看，
   两台设备必须是同一把，不然解不开对方的数据）。

## 记录什么、不记录什么

只读系统的 UsageEvents：

| 手机事件 | 写成 | 说明 |
|---|---|---|
| 切到某个 app | `app.activated` | 包名 + 应用名，没有窗口标题 |
| 屏幕亮 / 灭 | `screen.wake` / `screen.sleep` | |
| 锁屏 / 解锁 | `screen.locked` / `screen.unlocked` | |
| 每分钟 | `heartbeat` + `presence` | 和电脑同字段，时长表要靠它兜底 |

**不读**界面文字、不读输入法、不读通知内容、不读剪贴板。安卓这边能拿到的东西比电脑少，
时长和「在不在」这两层和电脑一致，所以日总结、日历、时长表都不用为手机另算。

## 工程结构

    android/
      build.ps1                     打包脚本（aapt2 → javac → d8 → zip → zipalign → apksigner）
      shim.js                       注入网页的补丁：把 window.__TAURI__.core.invoke 接到 Java 桥
      app/AndroidManifest.xml       权限、前台服务、开机自启
      app/java/com/fengli/beayy/
        BeayyApp.java               进程启动时把数据目录交给 Rust
        MainActivity.java           WebView + 权限引导 + 页面动作（开设置/退出）
        Assets.java                 127.0.0.1 上的小 HTTP 服务，把 assets/ui 端出来
        Bridge.java                 @JavascriptInterface：网页 → Rust（后台线程，回调回来）
        Native.java                 JNI 声明（libbeayy_mobile.so）
        Usage.java                  UsageEvents → 和电脑同构的事件
        Recorder.java               前台服务：每分钟落盘、每小时同步
        Boot.java                   开机自启
      app/res/                      图标

图省事没上 Kotlin/Compose——这套外壳就一个 WebView 加几条系统调用，Java 够用，而且不用再装 kotlinc。

## 已知限制（v1）

- **没有定位/停留点**：要后台定位权限，后面再加。
- **不能生成日总结**：`generate_daily` 还没接到手机上（电脑上照常生成，手机能看同步下来的）。
- 桌面端「原生」那一栏（Mac 助手、手机读屏）在安卓上是空的。
- 录音、手表中转按之前定下的方案继续停用。
- adb 里看日志：`adb logcat -s beayy`。

## 在真机上排查（这台平板是 Android 12 / MIUI）

```bash
adb logcat -s beayy                  # 我们自己打的日志（加载、采集、同步、权限）
adb shell run-as com.fengli.beayy ls -R files     # 数据目录（apk 带 debuggable 才能看）
adb shell run-as com.fengli.beayy cat files/logs/web.txt   # 网页报的错
adb shell pidof com.fengli.beayy
adb forward tcp:9222 localabstract:webview_devtools_remote_<pid>   # 然后 http://127.0.0.1:9222/json/list
```

远程调试能直接看 DOM、跑 JS（`window.__TAURI__.core.invoke("get_status")`），比截图猜快得多。
注意每次重装 apk，pid 会变，forward 要重设。

### 已经踩过的坑（都修了，别再改回去）

| 现象 | 原因 |
|---|---|
| 打开就是白屏，`onReceivedError` 也不报 | `Assets.head()` 用「连续两个 \n」判断请求头结束，浏览器发的是 CRLF，`\r` 把计数清零 → 一直等对端关连接。改成认 `\r\n\r\n`，并给 socket 加 8 秒读超时 |
| 打 apk 时 d8 崩：`NullPointerException: String.length() ... origin: MainActivity$1.class` | build-tools 34 里的 R8 8.2.2 处理那个匿名内部类有 bug。诊断用的 `WebViewClient`/`WebChromeClient` 改成具名静态内部类就好了 |
| 界面里设备、条数、今天全是空的 | 「写」走 `data_root()`（认 `BEAYY_DATA_ROOT`），「读」走 `default_root()`（按 OS 拼路径，安卓上落到 `files/Library/Application Support/Beayy`），两边不是同一个目录。已让 `default_root()` 也认这个变量 |
| 设备名每次重装都变 | 设备名文件存在 `default_root()` 下，跟着上一条一起搬家了。修好 `default_root()` 后就稳定了（旧目录的数据已并进来） |
| 「今天已记 N 条」永远是 0 | `get_status` 里写死的 0。改成数本机今天的分段 |
| 页面点「暂停」，还在接着记 | 暂停标记写进文件了，但前台服务那轮循环根本没读。每轮先查一次 `get_status.paused`，暂停时不采集、通知也改成「已暂停」 |

## 真机上验证过的

- 页面渲染、底部标签栏、今天/时间线/设备/总结各页都能打开
- 采集：`app.activated`、`heartbeat`、`presence`，时间戳用系统给的原始时刻
- 暂停 / 恢复：暂停后一分钟内不再落盘，恢复后立刻接上
- 坚果云同步双向：平板下载了电脑的 3327 条事件（今天页显示「在电脑前 1.9h」），电脑也拿到了平板传上去的 51 条
- 设备页：`Xiaomi clover`（本机，机型来自 `device.info`）+ `Windows · LZH`（已同步）
- 机型：外壳启动时把 `Build.BRAND/MODEL` 报给 Rust，写一条 `device.info` 进自己的分段（随分段同步），
  电脑那边设备页、今天页就显示「Xiaomi clover」而不是一串 id。前 5 分钟缓存，倒着找最近 40 个分段
- 「今天」的「手机」= iPhone + 安卓：iPhone 读 `app.focus`（成对），安卓把 `app.activated`/心跳/息屏折成成对的起止；
  两边都在用时时长相加、拿起次数合并，那一格写着型号
- 总结页「现在生成」：手机上也能跑（`mobile` 直接 `#[path]` 引 `src-tauri/src/daily.rs`，同一份代码），
  要在「设置 → 模型」里填网关/模型和密钥；生成的是手机本地的 `daily/日总结_YYYYMMDD.md`

## 还没做的

- 定点采集：停留点（`place.visit`）、定位回填还是电脑/iOS 那边的事，安卓版不采集位置。
- 23:30 的自动日总结只在电脑上跑；手机上要手动点「现在生成」。

## 签名

打包用本机生成的 `android/debug.keystore`（口令 `android`），自己装够了；要上应用商店得换自己的 keystore，
否则以后换签名就得卸载重装（数据会丢）。
