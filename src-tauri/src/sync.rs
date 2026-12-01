//! 多设备同步的调度和给网页的命令。同步本身在 beayy-sync（方案见 报告/方案_20261029_坚果云WebDAV同步.md）。
//! 一小时一轮（坚果云限 600 次请求/30 分钟，一轮只花 20 次上下）；「立即同步」有 60 秒冷却，免得连点把额度点光。
//! 测试版（--shadow）不同步，免得把影子目录传上去。

use beayy_core::{data_root, fields, local_device, shadow_mode, EventLog};
use beayy_sync::dav::DavConfig;
use serde_json::{json, Value};
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

/// 自动同步间隔：1 小时
const EVERY: Duration = Duration::from_secs(3600);
/// 手动同步冷却
const MANUAL_GAP: i64 = 60;

static RUNNING: AtomicBool = AtomicBool::new(false);
/// 这一轮是什么时候开始的（毫秒）
static STARTED: AtomicI64 = AtomicI64::new(0);
static NOW: OnceLock<Mutex<bool>> = OnceLock::new();
/// 上次「立即同步」的时刻（毫秒），用来做冷却
static LAST_MANUAL: AtomicI64 = AtomicI64::new(0);

/// 心跳停了这么久就当这一轮卡死了（网络挂死、线程崩了），别再让按钮和提示卡住不动。
/// 正常一轮里每传/下完一块都会动一下心跳，最长的一段静默是限速等待（80 分钟退避除外，那种情况本来就有 blocked_until）
const STALL_MS: i64 = 180_000;

/// 把闸门放掉的收尾：放在 Drop 里，中途 panic 也不会让「同步中」永远挂着
struct Running;

impl Drop for Running {
    fn drop(&mut self) {
        RUNNING.store(false, Ordering::SeqCst);
        STARTED.store(0, Ordering::SeqCst);
    }
}

/// 现在是不是真的在跑。心跳停了就自己把闸门放掉，免得一轮出事以后永远「正在同步」
fn running() -> bool {
    if !RUNNING.load(Ordering::SeqCst) {
        return false;
    }
    let beat = beayy_sync::heartbeat_ms().max(STARTED.load(Ordering::SeqCst));
    if beayy_sync::now_ms() - beat > STALL_MS {
        RUNNING.store(false, Ordering::SeqCst);
        STARTED.store(0, Ordering::SeqCst);
        return false;
    }
    true
}

/// 跑一轮（同一时间只跑一轮），记一条 sync.run
fn run(log: Option<&EventLog>) -> Option<beayy_sync::Report> {
    if RUNNING.swap(true, Ordering::SeqCst) {
        return None;
    }
    STARTED.store(beayy_sync::now_ms(), Ordering::SeqCst);
    let _guard = Running;
    let t = std::time::Instant::now();
    // 手机版只下载：它不采集电脑那种分段，自己算出的东西也不能当成某台设备的分段传上去
    #[cfg(target_os = "ios")]
    let r = beayy_sync::sync_download_only(&data_root(), &local_device());
    #[cfg(not(target_os = "ios"))]
    let r = beayy_sync::sync_once(&data_root(), &local_device());
    if let (Some(r), Some(log)) = (&r, log) {
        if r.uploaded + r.downloaded > 0 || !r.errors.is_empty() {
            log.write(
                "sync.run",
                fields! {"uploaded" => r.uploaded, "downloaded" => r.downloaded, "errors" => r.errors.len(), "seconds" => t.elapsed().as_secs()},
                None,
            );
        }
    }
    r
}

pub fn start(log: Arc<EventLog>) {
    if shadow_mode() {
        return;
    }
    std::thread::spawn(move || loop {
        // 一轮里万一 panic，记一笔、接着跑下一轮，别让后台同步整个停掉
        if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run(Some(&log)))).is_err() {
            log.write("sync.panic", fields! {"note" => "上一轮同步出错了，已跳过，等下一轮"}, None);
        }
        pull_profile();
        // 等一小时，期间页面点了「立即同步」就提前跑
        let mut waited = Duration::ZERO;
        while waited < EVERY {
            std::thread::sleep(Duration::from_secs(1));
            waited += Duration::from_secs(1);
            if std::mem::take(&mut *NOW.get_or_init(|| Mutex::new(false)).lock().unwrap()) {
                break;
            }
        }
    });
}

fn kick() {
    *NOW.get_or_init(|| Mutex::new(false)).lock().unwrap() = true;
}

// ---------- 连接坚果云 ----------

/// 填表连接：WebDAV 地址（默认坚果云）、邮箱、应用密码、同步目录。
/// 目录里已经有 meta.json 就是「加入」，否则「新建」；两种情况都返回一份给页面看的结果。
#[cfg_attr(not(beayy_mobile), tauri::command)]
pub async fn sync_connect(url: String, email: String, password: String, path: String) -> Result<Value, String> {
    let base = {
        let u = url.trim();
        if u.is_empty() {
            "https://dav.jianguoyun.com/dav/".to_string()
        } else if u.starts_with("http://") || u.starts_with("https://") {
            u.to_string()
        } else {
            format!("https://{u}")
        }
    };
    let email = email.trim().to_string();
    let password = password.trim().to_string();
    if email.is_empty() || password.is_empty() {
        return Err("邮箱和应用密码都要填".into());
    }
    let root = if path.trim().is_empty() { "/Beayy".to_string() } else { path.trim().to_string() };
    let cfg = DavConfig { base, user: email, pass: password, root };
    let c = beayy_sync::connect(&data_root(), cfg, &local_device())?;
    kick();
    Ok(json!({
        "created": c.created,
        "existing_files": c.existing_files,
        "note": if c.created { "这个目录之前没有 Beayy 数据，已经建好了" } else { "接上了已有的 Beayy 数据，密钥从网盘上取" },
    }))
}

#[cfg_attr(not(beayy_mobile), tauri::command)]
pub async fn sync_disconnect() {
    beayy_sync::disconnect(&data_root());
}

/// 「继续回填更早」：把每台远端设备的下载游标往前推 days 天，下一轮从那里接着下
#[cfg_attr(not(beayy_mobile), tauri::command)]
pub async fn sync_backfill(days: i64) -> Result<Value, String> {
    let days = days.clamp(1, 3650);
    let n = beayy_sync::rewind(&data_root(), days)?;
    kick();
    Ok(json!({"devices": n, "days": days}))
}

// ---------- 状态与手动同步 ----------

#[cfg_attr(not(beayy_mobile), tauri::command)]
pub fn sync_status() -> Value {
    let mut v = beayy_sync::status(&data_root());
    let on = running();
    v["running"] = json!(on);
    v["running_seconds"] = json!(if on {
        let started = STARTED.load(Ordering::SeqCst);
        if started == 0 { 0 } else { ((beayy_sync::now_ms() - started).max(0)) / 1000 }
    } else {
        0
    });
    v["shadow"] = json!(shadow_mode());
    v["every_seconds"] = json!(EVERY.as_secs());
    v["manual_gap"] = json!(MANUAL_GAP);
    let last = LAST_MANUAL.load(Ordering::SeqCst);
    let now = beayy_sync::now_ms();
    v["manual_wait"] = json!(if last == 0 { 0 } else { (MANUAL_GAP * 1000 - (now - last)).max(0) / 1000 });
    v
}

/// 立即同步一轮（给页面用）。整轮是阻塞的，扔到阻塞线程池跑，别占异步运行时、更别占主线程
#[cfg(not(beayy_mobile))]
#[tauri::command]
pub async fn sync_now() -> Result<Value, String> {
    tauri::async_runtime::spawn_blocking(sync_now_blocking).await.map_err(|e| format!("同步那一轮没跑完：{e}"))?
}

/// 手机版：手机 crate 里没有 tauri，直接跑
#[cfg(beayy_mobile)]
pub async fn sync_now() -> Result<Value, String> {
    sync_now_blocking()
}

/// 60 秒内点第二次直接回一句「刚同步过」，不发请求。
/// 后台正好在跑就先等它跑完（最多等 5 分钟），把那一轮的结果一起报出来——不再甩一句「正在同步」留在页面上。
fn sync_now_blocking() -> Result<Value, String> {
    let now = beayy_sync::now_ms();
    let last = LAST_MANUAL.load(Ordering::SeqCst);
    if last != 0 && now - last < MANUAL_GAP * 1000 {
        return Err(format!("刚同步过，{} 秒后才能再点（每小时还会自动同步一次）", (MANUAL_GAP * 1000 - (now - last)) / 1000));
    }
    // 后台那一轮还没跑完：等它，而不是报错（报错的话页面上那行字没人会去清）
    let deadline = now + 5 * 60 * 1000;
    while running() {
        if beayy_sync::now_ms() >= deadline {
            let st = beayy_sync::status(&data_root());
            let up = st["uploaded"].as_u64().unwrap_or(0);
            return Ok(json!({
                "uploaded": 0, "downloaded": 0, "errors": [],
                "note": format!("后台那一轮还在跑（网速慢或者要传的有点多），已经传上去 {up} 块；跑完页面会自己更新"),
            }));
        }
        std::thread::sleep(Duration::from_millis(400));
    }
    LAST_MANUAL.store(beayy_sync::now_ms(), Ordering::SeqCst);
    match run(None) {
        Some(r) => Ok(json!({"uploaded": r.uploaded, "downloaded": r.downloaded, "errors": r.errors})),
        // 刚好被后台那一轮抢了先：它已经把这轮要做的做了，等下一轮就好
        None => Ok(json!({"uploaded": 0, "downloaded": 0, "errors": [], "note": "刚跑完一轮，没有新东西要传"})),
    }
}

/// 头像和名称存在网盘的 named/account/profile.json，别的设备同步下来
const PROFILE_BLOCK: &str = "profile.json";

fn pull_profile() {
    let root = data_root();
    if beayy_sync::load(&root).is_none() {
        return;
    }
    if let Ok(Some(b)) = beayy_sync::get_named(&root, "account", PROFILE_BLOCK) {
        if let Ok(v) = serde_json::from_slice::<Value>(&b) {
            let updated = v["updated"].as_i64().unwrap_or(0);
            if updated > crate::data::profile_updated() {
                let _ = crate::data::write_profile(v["name"].as_str().unwrap_or(""), v["avatar"].as_str(), updated);
            }
        }
    }
}

/// 把名称和头像存到网盘上（登录着才做），返回 updated 时刻
pub fn push_profile(name: &str, avatar: Option<&str>) -> Result<i64, String> {
    let root = data_root();
    let updated = chrono::Utc::now().timestamp_millis();
    let body = json!({"name": name, "avatar": avatar, "updated": updated});
    beayy_sync::put_named(&root, "account", PROFILE_BLOCK, body.to_string().as_bytes())?;
    Ok(updated)
}

// ---------- 命令行 ----------

/// 命令行：beayy --sync-connect <邮箱> <应用密码> [目录]｜--sync-status｜--sync-once｜--sync-backfill <天>｜--sync-logout
pub fn cli(args: &[String]) -> Option<i32> {
    let root = data_root();
    let out = match args.get(1).map(String::as_str) {
        Some("--sync-connect") => {
            let cfg = DavConfig {
                base: "https://dav.jianguoyun.com/dav/".into(),
                user: args.get(2)?.clone(),
                pass: args.get(3)?.clone(),
                root: args.get(4).cloned().unwrap_or_else(|| "/Beayy".into()),
            };
            beayy_sync::connect(&root, cfg, &local_device()).map(|c| {
                format!("已连接（{}），网盘上已有 {} 个文件", if c.created { "新建" } else { "加入" }, c.existing_files)
            })
        }
        Some("--sync-status") => Ok(serde_json::to_string_pretty(&beayy_sync::status(&root)).unwrap()),
        Some("--sync-once") => {
            let t = std::time::Instant::now();
            match beayy_sync::sync_once(&root, &local_device()) {
                Some(r) => Ok(format!(
                    "上传 {}，下载 {}，{:.1} 秒{}",
                    r.uploaded,
                    r.downloaded,
                    t.elapsed().as_secs_f64(),
                    if r.errors.is_empty() { String::new() } else { format!("；出错：{}", r.errors.join("；")) }
                )),
                None => Err("没开同步".into()),
            }
        }
        Some("--sync-backfill") => beayy_sync::rewind(&root, args.get(2).and_then(|s| s.parse().ok()).unwrap_or(30)).map(|n| format!("已把 {n} 台设备的下载游标往前推")),
        Some("--sync-logout") => {
            beayy_sync::disconnect(&root);
            Ok("已断开（网盘上的数据没动）".into())
        }
        _ => return None,
    };
    match out {
        Ok(s) => {
            println!("{s}");
            Some(0)
        }
        Err(e) => {
            eprintln!("{e}");
            Some(1)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 一轮出事了（线程崩了、网络挂死）：「正在同步」不能永远挂着——用户看到的就是
    /// 按钮点不动、页面上一直写「正在同步，等这一轮跑完」，而且同步跑完也不变。
    #[test]
    fn gate_never_sticks() {
        // 1. 刚开始跑：算在跑
        RUNNING.store(true, Ordering::SeqCst);
        STARTED.store(beayy_sync::now_ms(), Ordering::SeqCst);
        assert!(running(), "刚开始跑，应该算在跑");

        // 2. 心跳和开始时间都停在 10 分钟前：当成卡住了，把闸门放开
        STARTED.store(beayy_sync::now_ms() - STALL_MS - 1000, Ordering::SeqCst);
        assert!(!running(), "心跳停了这么久，应该当成没在跑");
        assert!(!RUNNING.load(Ordering::SeqCst), "闸门要真的放开，让下一轮能进来");

        // 3. 收尾守卫在 panic 时也要放闸
        RUNNING.store(true, Ordering::SeqCst);
        STARTED.store(beayy_sync::now_ms(), Ordering::SeqCst);
        let r = std::panic::catch_unwind(|| {
            let _guard = Running;
            panic!("一轮里炸了");
        });
        assert!(r.is_err());
        assert!(!RUNNING.load(Ordering::SeqCst), "panic 之后闸门也要放开");
        assert_eq!(STARTED.load(Ordering::SeqCst), 0, "开始时刻要清掉");
    }
}
