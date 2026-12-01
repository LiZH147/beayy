//! Beayy 手机版的 Rust 核心：和电脑同一套数据代码。iPhone app（录音/ios）里的网页视图加载同一套 ui/，
//! 网页的 `invoke(命令, 参数)` 经 Swift 转到这里的 `beayy_call`，按命令名调到和电脑一样的函数，返回 JSON。
//! - 数据代码直接引用电脑外壳的源文件（#[path]），算法只有一份；只编不依赖桌面的部分（不采集、不读屏幕使用、没有菜单栏和更新）。
//! - 账号同步只下载：电脑的分段、摘要拉下来，界面照电脑那样算；录音、停留点经账号同步拿、手机自己也能算，
//!   写进带「-m」后缀的设备目录（读的时候按停留点 id、段 id、句子去重）。电脑关机时手机也看得到。
//! - 定位、手表录音中转、加密上传是原生 Swift；账号凭据读这里存的同一份（数据目录 sync/account）。
//! 方案见 报告/方案_20261021_手机同一套代码.md

#[path = "../../src-tauri/src/data.rs"]
#[allow(dead_code)]
mod data;
#[path = "../../src-tauri/src/amap.rs"]
mod amap;
#[path = "../../src-tauri/src/sync.rs"]
#[allow(dead_code)]
mod sync;
#[path = "../../src-tauri/src/storage.rs"]
mod storage;
#[path = "../../src-tauri/src/icons.rs"]
mod icons;
#[path = "../../src-tauri/src/daily.rs"]
#[allow(dead_code)]
mod daily;

use beayy_core::{data_root, default_root, EventLog};
use beayy_remote::Relay;
use serde::de::DeserializeOwned;
use serde_json::{json, Map, Value};
use std::ffi::{c_char, CStr, CString};
use std::sync::{Arc, Mutex, Once};
use std::time::Duration;

/// 录音和停留点（走坚果云）多久一轮。原来 2 分钟一轮，但每次都是 WebDAV 请求，
/// 坚果云限 600 次/30 分钟，2 分钟一轮直接把额度点光，改成 1 小时
const CLOUD_EVERY: Duration = Duration::from_secs(3600);

static CLOUD: Mutex<String> = Mutex::new(String::new());
static START: Once = Once::new();

/// 这台手机在同步里的设备名：android-<8 位十六进制>（iOS 是 iosapp-…），第一次启动生成存在数据目录。
/// 不能和电脑那边的 iphone-…（屏幕使用、停留点）同名，否则同步会以为那是本机的、不下载
fn device_id() -> String {
    let f = default_root().join("mobile_device");
    if let Ok(s) = std::fs::read_to_string(&f) {
        if !s.trim().is_empty() {
            return s.trim().to_string();
        }
    }
    let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
    let prefix = if cfg!(target_os = "android") { "android" } else { "iosapp" };
    let id = format!("{prefix}-{:08x}", (t.subsec_nanos() ^ t.as_secs() as u32).wrapping_mul(2654435761));
    let _ = std::fs::create_dir_all(default_root());
    let _ = std::fs::write(&f, &id);
    id
}

/// 手机自己采集的事件写入器（Android 的前台应用、屏幕亮灭这些）。
/// 用的是和电脑同一个 EventLog：分段规则（UTC 向下取整 10 分钟）、字段顺序、文件路径都一样，
/// 所以手机写的分段电脑直接就能读，同步上去也不用额外转换。
fn event_log() -> &'static beayy_core::EventLog {
    static LOG: std::sync::OnceLock<beayy_core::EventLog> = std::sync::OnceLock::new();
    LOG.get_or_init(|| beayy_core::EventLog::new(data_root(), beayy_core::local_device()))
}

/// 批量写事件。args：{"events":[{"type":"window.changed","at":"2026-10-29T07:00:00.000Z","fields":{…}}]}
/// at 可省（默认现在）；fields 里的键按电脑那边的命名（app_name、bundle_id、window_title…）
fn record_events(a: &Map<String, Value>) -> Result<Value, String> {
    let list = a.get("events").and_then(|v| v.as_array()).ok_or("少 events")?;
    let log = event_log();
    let mut n = 0;
    for e in list.iter().take(5000) {
        let Some(ty) = e.get("type").and_then(|v| v.as_str()) else { continue };
        let at = e
            .get("at")
            .and_then(|v| v.as_str())
            .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
            .map(|d| d.with_timezone(&chrono::Utc));
        let fields = match e.get("fields") {
            Some(Value::Object(m)) => m.clone(),
            _ => Map::new(),
        };
        log.write(ty, fields, at);
        n += 1;
    }
    Ok(json!({"written": n, "device": beayy_core::local_device()}))
}

/// 网页报错写进数据目录 logs/web.txt（手机上没有开发者工具，排查用）
fn web_log(text: &str) {
    let dir = default_root().join("logs");
    let _ = std::fs::create_dir_all(&dir);
    use std::io::Write;
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(dir.join("web.txt")) {
        let _ = writeln!(f, "{} {}", chrono::Utc::now().to_rfc3339(), text.chars().take(2000).collect::<String>());
    }
}

/// 外壳报上来的机型（安卓：Build.BRAND/MODEL、系统版本）。
/// 写一条 `device.info` 进自己的分段——分段本来就会同步，电脑那边不用另开通道就能显示型号。
fn set_device_info(a: &Map<String, Value>) -> Result<Value, String> {
    let mut f = Map::new();
    for k in ["brand", "model", "android", "sdk"] {
        if let Some(v) = a.get(k) {
            if !v.is_null() {
                f.insert(k.to_string(), v.clone());
            }
        }
    }
    f.insert("platform".into(), json!(if cfg!(target_os = "android") { "android" } else { "ios" }));
    *DEVICE_INFO.lock().unwrap() = Some(Value::Object(f.clone()));
    // 一个进程只写一次，别把事件流刷满
    static ONCE: Once = Once::new();
    ONCE.call_once(|| event_log().write("device.info", f, None));
    Ok(json!({ "ok": true }))
}

/// 外壳报上来的机型（只存在内存里，界面要看的时候用）
static DEVICE_INFO: Mutex<Option<Value>> = Mutex::new(None);

/// 暂停记录：写一个标记文件（里面是「恢复的时刻」毫秒，0 表示一直暂停）。
/// 外壳的前台服务每轮读一次，暂停时就不采集；到点自动恢复，重启手机也不会丢。
fn set_paused(a: &Map<String, Value>) -> Result<Value, String> {
    let paused = a.get("paused").and_then(|v| v.as_bool()).unwrap_or(false);
    let minutes = a.get("minutes").and_then(|v| v.as_i64());
    let root = data_root();
    let f = root.join("capture_paused");
    if paused {
        let _ = std::fs::create_dir_all(&root);
        let until = minutes.map(|m| chrono::Utc::now().timestamp_millis() + m * 60_000).unwrap_or(0);
        std::fs::write(&f, until.to_string()).map_err(|e| format!("写入暂停标记失败：{e}"))?;
    } else {
        let _ = std::fs::remove_file(&f);
    }
    Ok(json!({"paused": paused_now()}))
}

/// 现在是不是暂停中（记的时刻过了就自动解除，顺手把文件删掉）
pub fn paused_now() -> bool {
    let f = data_root().join("capture_paused");
    let Ok(s) = std::fs::read_to_string(&f) else { return false };
    let until: i64 = s.trim().parse().unwrap_or(0);
    if until == 0 {
        return true; // 一直暂停
    }
    if chrono::Utc::now().timestamp_millis() < until {
        return true;
    }
    let _ = std::fs::remove_file(&f); // 到点了，自动恢复
    false
}

/// 采集状态：安卓外壳（前台服务、权限页）更新，界面的「记录中／缺权限」照这个显示
static CAPTURE: Mutex<Option<Value>> = Mutex::new(None);

fn set_capture_state(a: &Map<String, Value>) -> Result<Value, String> {
    let mut g = CAPTURE.lock().unwrap();
    *g = Some(Value::Object(a.clone()));
    Ok(json!({"ok": true}))
}

/// 今天（本地日期）本机记了多少条：只数本机设备目录里属于今天的那些分段，别去扫全量
fn events_today() -> u64 {
    let dir = data_root().join("devices").join(beayy_core::local_device()).join("segments");
    let today = chrono::Local::now().date_naive();
    let mut n = 0u64;
    let Ok(rd) = std::fs::read_dir(&dir) else { return 0 };
    for e in rd.filter_map(|e| e.ok()) {
        let name = e.file_name().to_string_lossy().to_string();
        let Some(t) = chrono::NaiveDateTime::parse_from_str(&name, "%Y-%m-%dT%H-%M-%SZ").ok() else { continue };
        let t = chrono::DateTime::<chrono::Utc>::from_naive_utc_and_offset(t, chrono::Utc).with_timezone(&chrono::Local);
        if t.date_naive() != today && (t + chrono::Duration::minutes(10)).date_naive() != today {
            continue;
        }
        if let Ok(bytes) = std::fs::read(e.path().join("events.jsonl")) {
            n += bytes.iter().filter(|c| **c == b'\n').count() as u64;
        }
    }
    n
}

/// 手机版的状态：没有采集、没有权限，只有同步和录音的进度
fn get_status() -> Value {
    json!({
        "mobile": true,
        "platform": if cfg!(target_os = "android") { "android" } else { "ios" },
        "capturing": CAPTURE.lock().unwrap().as_ref().map(|c| c["recording"].as_bool().unwrap_or(false)).unwrap_or(false),
        "paused": paused_now(),
        "permissions": CAPTURE.lock().unwrap().clone().map(|c| c["permissions"].clone()).unwrap_or_else(|| json!({})),
        "capture": CAPTURE.lock().unwrap().clone().unwrap_or(Value::Null),
        "events_today": events_today(),
        "device": beayy_core::local_device(), "version": env!("CARGO_PKG_VERSION"),
        "cloud_sync": CLOUD.lock().unwrap().clone(), "relay_sync": "", "login_item": false,
    })
}

/// 启动后台：账号同步（只下载）、录音和停留点。只跑一次
fn start() {
    START.call_once(|| {
        std::env::set_var("BEAYY_DEVICE", device_id());
        let root = data_root();
        // iOS 只当阅读端：同步日志不放进 devices/，否则设备页会把它当「这台」、去查电脑那些权限。
        // Android 是自己采集的（前台应用、屏幕亮灭），设备目录里就是真数据，一个字都不能删
        #[cfg(not(target_os = "android"))]
        let _ = std::fs::remove_dir_all(root.join("devices").join(beayy_core::local_device()));
        sync::start(Arc::new(EventLog::new(root.join("mobile"), beayy_core::local_device())));
        std::thread::spawn(move || {
            let mut relay = Relay::default();
            relay.device_suffix = "-m".into();
            loop {
                let msg = match beayy_remote::cloud::round(&mut relay, &root, Duration::from_secs(90)) {
                    Ok(n) => n.summary(),
                    Err(e) => e,
                };
                *CLOUD.lock().unwrap() = msg;
                std::thread::sleep(CLOUD_EVERY);
            }
        });
    });
}

// ---------- 网页的命令 ----------

/// 取一个参数：网页按 Tauri 的习惯传驼峰（placeId），也认下划线
fn arg<T: DeserializeOwned>(a: &Map<String, Value>, snake: &str) -> Result<T, String> {
    let camel: String = snake.split('_').enumerate().map(|(i, p)| if i == 0 { p.to_string() } else { p[..1].to_uppercase() + &p[1..] }).collect();
    let v = a.get(&camel).or_else(|| a.get(snake)).cloned().unwrap_or(Value::Null);
    serde_json::from_value(v).map_err(|e| format!("参数 {snake} 不对：{e}"))
}

fn ok<T: serde::Serialize>(v: T) -> Result<Value, String> {
    serde_json::to_value(v).map_err(|e| e.to_string())
}

/// 命令名 → 和电脑同一个函数。返回 Ok(结果) 或 Err(错误文字)
fn dispatch(cmd: &str, a: &Map<String, Value>) -> Result<Value, String> {
    use pollster::block_on as wait;
    match cmd {
        "get_status" => ok(get_status()),
        "web_log" => { web_log(&arg::<String>(a, "text")?); ok(()) }
        "record_events" => record_events(a),
        "set_capture_state" => set_capture_state(a),
        "set_paused" => ok(set_paused(a)?),
        "set_device_info" => set_device_info(a),
        "generate_daily" => {
            let d = chrono::NaiveDate::parse_from_str(&arg::<String>(a, "date")?, "%Y-%m-%d").map_err(|e| e.to_string())?;
            ok(daily::generate(d)?)
        }
        // 电脑上那几个只有桌面才有的命令：手机版给个「没有」的答复，界面照常能画
        "update_status" => ok(json!({"disabled": true})),
        "phone_read_now" => ok(Value::Null),
        "open_data_dir" => ok(Value::Null),
        "native_status" => ok(json!({"available": false})),
        "native_action" => Err("手机版没有这个操作".into()),
        "set_login_item" => ok(Value::Null),
        "set_api_key" => ok(data::set_api_key(arg(a, "key")?)?),
        "set_relay_token" => ok(data::set_relay_token(arg(a, "token")?)?),
        "list_days" => ok(data::list_days()),
        "get_day" => ok(data::get_day(arg(a, "date")?)),
        "get_rules" => ok(data::get_rules()),
        "save_rules" => ok(data::save_rules(arg(a, "rules")?)?),
        "get_settings" => ok(data::get_settings()),
        "save_settings" => ok(data::save_settings(arg(a, "settings")?)?),
        "storage_stats" => ok(wait(storage::storage_stats())),
        "llm_status" => ok(wait(data::llm_status())),
        "test_model" => ok(wait(data::test_model())?),
        "delete_since" => ok(data::delete_since(arg(a, "minutes")?, arg(a, "today")?)?),
        "list_devices" => ok(data::list_devices()),
        "rename_device" => ok(data::rename_device(arg(a, "id")?, arg(a, "name")?)?),
        "recent_events" => ok(data::recent_events(arg(a, "device")?, arg(a, "before")?, arg(a, "limit")?, arg(a, "types")?)?),
        "set_place_label" => ok(data::set_place_label(arg(a, "lat")?, arg(a, "lon")?, arg(a, "label")?, arg(a, "kind")?)?),
        "set_place_pick" => ok(data::set_place_pick(arg(a, "id")?, arg(a, "shop")?, arg(a, "kind")?, arg(a, "lat")?, arg(a, "lon")?)?),
        "clear_place_pick" => ok(data::clear_place_pick(arg(a, "id")?)?),
        "list_place_labels" => ok(data::list_place_labels()),
        "place_stats" => ok(data::place_stats(arg(a, "days")?)),
        "edit_place_label" => ok(data::edit_place_label(arg(a, "index")?, arg(a, "label")?, arg(a, "kind")?, arg(a, "r")?, arg(a, "address")?)?),
        "get_profile" => ok(data::get_profile()),
        "save_profile" => ok(wait(data::save_profile(arg(a, "name")?, arg(a, "avatar")?))?),
        "list_projects" => ok(data::list_projects()),
        "merge_project" => ok(data::merge_project(arg(a, "from")?, arg(a, "into")?)?),
        "set_project_domain" => ok(data::set_project_domain(arg(a, "project")?, arg(a, "domain")?)?),
        "set_amap_key" => ok(amap::set_amap_key(arg(a, "key")?)?),
        "amap_js_config" => ok(wait(amap::amap_js_config())),
        "set_amap_js" => ok(amap::set_amap_js(arg(a, "key")?, arg(a, "code")?)?),
        "amap_around" => ok(amap::amap_around(arg(a, "lat")?, arg(a, "lon")?, arg(a, "radius")?)?),
        "amap_search" => ok(amap::amap_search(arg(a, "text")?, arg(a, "lat")?, arg(a, "lon")?)?),
        "amap_map" => ok(amap::amap_map(arg(a, "points")?, arg(a, "width")?, arg(a, "height")?, arg(a, "selected")?, arg(a, "often")?)?),
        "get_icons" => ok(wait(icons::get_icons(arg(a, "ids")?, arg(a, "phone")?))),
        "sync_status" => ok(sync::sync_status()),
        "sync_now" => ok(wait(sync::sync_now())?),
        "sync_connect" => ok(wait(sync::sync_connect(arg(a, "url")?, arg(a, "email")?, arg(a, "password")?, arg(a, "path")?))?),
        "sync_disconnect" => {
            wait(sync::sync_disconnect());
            ok(())
        }
        "sync_backfill" => ok(wait(sync::sync_backfill(arg(a, "days")?))?),
        _ => Err(format!("手机版没有这个功能：{cmd}")),
    }
}

/// 网页调一个命令：cmd 是命令名，args 是 JSON 对象；返回 `{"ok": 结果}` 或 `{"err": "…"}`（用 beayy_free 释放）。
/// 会阻塞（联网的命令要几秒），Swift 在后台队列里调
///
/// # Safety
/// cmd、args 要是有效的、以 0 结尾的 UTF-8 字符串
#[no_mangle]
pub unsafe extern "C" fn beayy_call(cmd: *const c_char, args: *const c_char) -> *mut c_char {
    let cmd = CStr::from_ptr(cmd).to_string_lossy().to_string();
    let args = CStr::from_ptr(args).to_string_lossy().to_string();
    CString::new(call_json(&cmd, &args)).unwrap_or_default().into_raw()
}

/// 命令名 + JSON 参数 → JSON 结果（{\"ok\":…} 或 {\"err\":…}）。
/// iOS 走上面的 C 接口、Android 走下面的 JNI，两边最后都落到这里；出错也不会把进程带崩。
pub fn call_json(cmd: &str, args: &str) -> String {
    start();
    let a: Map<String, Value> = serde_json::from_str(args).unwrap_or_default();
    let out = match std::panic::catch_unwind(|| dispatch(cmd, &a)) {
        Ok(Ok(v)) => json!({ "ok": v }),
        Ok(Err(e)) => json!({ "err": e }),
        Err(_) => json!({ "err": format!("{cmd} 出错了") }),
    };
    out.to_string()
}

/// Android：外壳启动时先把私有数据目录递进来（安卓上 HOME 是 "/"，不能靠它猜）。
/// 必须在任何 beayy_call 之前调；set_var 只在进程启动早期安全，这里正是那个时刻
#[cfg(target_os = "android")]
#[no_mangle]
pub extern "system" fn Java_com_fengli_beayy_Native_init<'l>(
    mut env: jni::JNIEnv<'l>,
    _class: jni::objects::JClass<'l>,
    path: jni::objects::JString<'l>,
) {
    if let Ok(s) = env.get_string(&path) {
        let dir = String::from(s);
        if !dir.is_empty() {
            std::env::set_var("BEAYY_DATA_ROOT", &dir);
            std::env::set_var("HOME", &dir);
        }
    }
}

/// Android：Java 侧 com.fengli.beayy.Native.call(cmd, argsJson) 落到这里。
/// 和 beayy_call 同一套实现，返回的是 Java 字符串（由 JVM 管理，不用 beayy_free）
#[cfg(target_os = "android")]
#[no_mangle]
pub extern "system" fn Java_com_fengli_beayy_Native_call<'l>(
    mut env: jni::JNIEnv<'l>,
    _class: jni::objects::JClass<'l>,
    cmd: jni::objects::JString<'l>,
    args: jni::objects::JString<'l>,
) -> jni::sys::jstring {
    let cmd: String = env.get_string(&cmd).map(|s| s.into()).unwrap_or_default();
    let args: String = env.get_string(&args).map(|s| s.into()).unwrap_or_default();
    match env.new_string(call_json(&cmd, &args)) {
        Ok(s) => s.into_raw(),
        Err(_) => std::ptr::null_mut(),
    }
}

/// 启动后台同步（app 启动时调一次；beayy_call 也会顺带启动）
#[no_mangle]
pub extern "C" fn beayy_start() {
    start();
}

/// 释放 beayy_call 返回的字符串
///
/// # Safety
/// p 必须是 beayy_call 返回的、还没释放过的指针
#[no_mangle]
pub unsafe extern "C" fn beayy_free(p: *mut c_char) {
    if !p.is_null() {
        drop(CString::from_raw(p));
    }
}
