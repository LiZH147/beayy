//! 多设备同步客户端（坚果云 WebDAV 版）。
//!
//! 没有账号体系：凭据就是「WebDAV 地址 + 邮箱 + 应用密码」，数据密钥存在网盘的 meta.json 里，
//! 新设备填同样四项就能读同一批数据。
//!
//! - 同步单位是一个文件：分段 `devices/<设备>/segments/<年>/<月>/<日>/<分段>.enc`，
//!   本机写的 10 分钟摘要 `devices/<设备>/summaries/<年>/<月>/<日>/sum.<文件名>.enc`（时间线显示是哪台电脑的）。
//! - 设备改名：本机的 `<数据根>/device_names.json` 变了就传一份 `devices/<设备>/names/<毫秒>.enc`（只追加，不重写）；
//!   别的设备下载到 `devices/<设备>/device_names.json`，读取时按改名时刻取最新的。
//! - 下载来的设备目录里放一个 `.synced` 标记：换网盘、重新连以后，也不会把别人的数据当成自己的再传上去。
//! - 上传前先 deflate 压缩，再用 XChaCha20-Poly1305 加密（随机 24 字节 nonce 放在密文前，AAD＝`<设备>/<块名>`）。
//! - 增量靠「按天分目录 + ETag」：PROPFIND 一次最多 750 条，一天 144 个分段刚好一次列完；
//!   记下每块的 ETag，只下载没见过或变了的。
//! - 所有请求串行、限速（见 `dav::RateLimit`），被限流就退避到小时级。
//!
//! 本地数据格式（`devices/**/events.jsonl`）和旧版完全一样，迁移只动 `sync/` 目录，见 `migrate_legacy`。

pub mod dav;

use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
use base64::Engine;
use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{XChaCha20Poly1305, XNonce};
use dav::{Dav, DavConfig, DavError};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

/// 一轮里最多下多少块（第一次接进来时要回填，别一口气把额度吃光）
const MAX_DOWNLOAD_PER_ROUND: usize = 300;
/// 分段多少分钟后算「封口」，可以上传（10 分钟的段，留 30 秒余量）
const SEAL_AFTER_SECS: u64 = 630;

const SYNCED: &str = ".synced";
/// 设备改名的本机文件名
const NAMES_FILE: &str = "device_names.json";
/// 摘要块名的前缀（分段名都以年份开头，不会撞）
const SUM: &str = "sum.";
const META: &str = "meta.json";

// ---------- 配置 ----------

/// 一套同步配置：网盘地址与凭据 + 数据密钥
#[derive(Clone)]
pub struct Config {
    pub dav: DavConfig,
    pub key: [u8; 32],
    /// 网盘那一侧的标识（meta.json 里那份，换网盘会变）
    pub sync_id: String,
}

impl Config {
    fn cipher(&self) -> XChaCha20Poly1305 {
        XChaCha20Poly1305::new((&self.key).into())
    }
}

fn use_keychain() -> bool {
    cfg!(target_os = "macos") && std::env::var("BEAYY_DATA_ROOT").is_err()
}

fn config_file(root: &Path) -> PathBuf {
    root.join("sync").join("config.json")
}

fn config_json(c: &Config) -> String {
    json!({
        "v": 1,
        "base": c.dav.base,
        "user": c.dav.user,
        "pass": c.dav.pass,
        "path": c.dav.root,
        "key": B64.encode(c.key),
        "sync_id": c.sync_id,
    })
    .to_string()
}

fn config_from_json(s: &str) -> Option<Config> {
    let v: Value = serde_json::from_str(s).ok()?;
    let key: [u8; 32] = B64.decode(v["key"].as_str()?).ok()?.try_into().ok()?;
    Some(Config {
        dav: DavConfig {
            base: v["base"].as_str()?.to_string(),
            user: v["user"].as_str()?.to_string(),
            pass: v["pass"].as_str()?.to_string(),
            root: v["path"].as_str().unwrap_or("/Beayy").to_string(),
        },
        key,
        sync_id: v["sync_id"].as_str().unwrap_or("").to_string(),
    })
}

/// 读本机保存的同步配置；没连过返回 None
pub fn load(root: &Path) -> Option<Config> {
    let text = if use_keychain() {
        let o = std::process::Command::new("/usr/bin/security")
            .args(["find-generic-password", "-s", "com.fengli.beayy", "-a", "sync-dav", "-w"])
            .output()
            .ok()?;
        if !o.status.success() {
            return None;
        }
        String::from_utf8_lossy(&o.stdout).trim().to_string()
    } else {
        fs::read_to_string(config_file(root)).ok()?
    };
    config_from_json(&text)
}

fn save(root: &Path, c: &Config) -> Result<(), String> {
    let text = config_json(c);
    if use_keychain() {
        let ok = std::process::Command::new("/usr/bin/security")
            .args(["add-generic-password", "-U", "-s", "com.fengli.beayy", "-a", "sync-dav", "-w", &text])
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        return if ok { Ok(()) } else { Err("写入钥匙串失败".into()) };
    }
    let f = config_file(root);
    if let Some(d) = f.parent() {
        fs::create_dir_all(d).map_err(|e| e.to_string())?;
    }
    fs::write(&f, text).map_err(|e| e.to_string())?;
    // Windows 上没有钥匙串，口令文件别让别的用户读
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&f, fs::Permissions::from_mode(0o600));
    }
    Ok(())
}

/// 断开本机同步（网盘上的数据不动，本机记录也不删，重新连同一个网盘接着用）
pub fn disconnect(root: &Path) {
    if use_keychain() {
        let _ = std::process::Command::new("/usr/bin/security")
            .args(["delete-generic-password", "-s", "com.fengli.beayy", "-a", "sync-dav"])
            .output();
    }
    let _ = fs::remove_file(config_file(root));
}

// ---------- 旧版迁移 ----------

/// 旧版（账号＋sync.beayy.com）在本机留下的东西：`sync/account` 配对码、`sync/state.json` 的服务器游标。
/// 这些在新版里没有意义，但里面藏着旧的数据密钥，所以改名留着，不删。
/// 本地采集的数据（`devices/**/events.jsonl`、`summaries/**`）一个字节都不动。
pub fn migrate_legacy(root: &Path) {
    let dir = root.join("sync");
    let account = dir.join("account");
    if account.exists() {
        let _ = fs::rename(&account, dir.join("account.legacy.json"));
    }
    let state = dir.join("state.json");
    if state.exists() {
        // 旧的 up/since 是「对旧服务器」的进度，留着会让新网盘以为已经传过了
        let _ = fs::rename(&state, dir.join("state.legacy.json"));
    }
}

// ---------- 连接：初始化或加入 ----------

/// 连接结果
pub struct Connected {
    /// 这个网盘目录是这次新建的（之前没有 meta.json）
    pub created: bool,
    /// 这个目录里已有的数据块数（判断是否真的空）
    pub existing_files: usize,
}

/// 连接一个网盘目录：有 meta.json 就加入，没有就初始化。
/// 初始化＝生成数据密钥、把 `meta.json` 写上去；加入＝读 `meta.json` 拿密钥。
pub fn connect(root: &Path, cfg: DavConfig, device: &str) -> Result<Connected, String> {
    migrate_legacy(root);
    let mut dav = Dav::new(cfg.clone());
    dav.check().map_err(|e| e.to_string())?;

    // 同步根自己也要建：mkcol_all("") 什么都不做，而真实网盘对「往不存在的目录里 PUT」回 409
    dav.mkcol("").map_err(|e| e.to_string())?;
    dav.mkcol("devices").map_err(|e| e.to_string())?;

    let existed = match dav.get(META) {
        Ok(Some(bytes)) => Some(bytes),
        Ok(None) => None,
        Err(e) => return Err(e.to_string()),
    };

    let (key, sync_id, created) = match existed {
        Some(bytes) => {
            let v: Value = serde_json::from_slice(&bytes).map_err(|_| "网盘上的 meta.json 坏了".to_string())?;
            let key: [u8; 32] = B64
                .decode(v["key"].as_str().unwrap_or(""))
                .ok()
                .and_then(|b| b.try_into().ok())
                .ok_or("网盘上的 meta.json 里没有可用的数据密钥")?;
            (key, v["sync_id"].as_str().unwrap_or("").to_string(), false)
        }
        None => {
            let mut key = [0u8; 32];
            getrandom::getrandom(&mut key).map_err(|e| e.to_string())?;
            let mut idb = [0u8; 8];
            getrandom::getrandom(&mut idb).map_err(|e| e.to_string())?;
            let sync_id = idb.iter().map(|b| format!("{b:02x}")).collect::<String>();
            let meta = json!({"v": 1, "sync_id": sync_id, "key": B64.encode(key), "created": chrono::Utc::now().to_rfc3339(), "app": "beayy"});
            dav.put(META, meta.to_string().as_bytes()).map_err(|e| e.to_string())?;
            (key, sync_id, true)
        }
    };

    let c = Config { dav: cfg.clone(), key, sync_id };
    save(root, &c)?;

    // 记一下这台设备
    let info = json!({
        "name": friendly_name(device),
        "platform": if cfg!(target_os = "macos") { "macos" } else if cfg!(target_os = "windows") { "windows" } else { "other" },
        "updated": chrono::Utc::now().timestamp_millis(),
    });
    dav.mkcol_all(&format!("devices/{device}")).map_err(|e| e.to_string())?;
    let mut dav2 = dav;
    dav2.put(&format!("devices/{device}/info.json"), info.to_string().as_bytes()).map_err(|e| e.to_string())?;

    let existing_files = list_all_devices(&mut dav2).map(|v| v.len()).unwrap_or(0);
    reset_state(root);
    Ok(Connected { created, existing_files })
}

fn friendly_name(device: &str) -> String {
    match device.split_once('-') {
        Some(("mac", h)) => format!("Mac · {h}"),
        Some(("win", h)) => format!("Windows · {h}"),
        Some(("iosapp", _)) => "iPhone（Beayy）".into(),
        _ => device.to_string(),
    }
}

/// 新连接＝新进度：上传记录、ETag 表、日期游标全部作废，重新按本地数据传一遍
fn reset_state(root: &Path) {
    let mut st = read_state(root);
    st.up.clear();
    st.etags.clear();
    st.last_day.clear();
    st.raw.insert("need_upload".into(), json!(true));
    write_state(root, &st);
}

// ---------- 加密 ----------

fn seal(c: &Config, device: &str, name: &str, plain: &[u8]) -> Result<Vec<u8>, String> {
    let packed = miniz_oxide::deflate::compress_to_vec(plain, 6);
    let mut nonce = [0u8; 24];
    getrandom::getrandom(&mut nonce).map_err(|e| e.to_string())?;
    let aad = format!("{device}/{name}");
    let ct = c
        .cipher()
        .encrypt(XNonce::from_slice(&nonce), Payload { msg: &packed, aad: aad.as_bytes() })
        .map_err(|_| "加密失败")?;
    let mut out = nonce.to_vec();
    out.extend(ct);
    Ok(out)
}

fn open(c: &Config, device: &str, name: &str, blob: &[u8]) -> Result<Vec<u8>, String> {
    if blob.len() < 24 {
        return Err("块太短".into());
    }
    let aad = format!("{device}/{name}");
    let packed = c
        .cipher()
        .decrypt(XNonce::from_slice(&blob[..24]), Payload { msg: &blob[24..], aad: aad.as_bytes() })
        .map_err(|_| "解密失败：密钥不对，或块被改过")?;
    miniz_oxide::inflate::decompress_to_vec_with_limit(&packed, 512 * 1024 * 1024).map_err(|_| "解压失败".to_string())
}

// ---------- 路径 ----------

fn safe_name(s: &str) -> bool {
    !s.is_empty() && s.len() <= 80 && s.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
}

/// 分段名 2026-10-29T03-00-00Z → 2026/10/29；不是这个形状就返回 None
fn day_of(name: &str) -> Option<String> {
    let d = name.get(0..10)?;
    let mut it = d.split('-');
    let (y, m, dd) = (it.next()?, it.next()?, it.next()?);
    if y.len() == 4 && m.len() == 2 && dd.len() == 2 && y.chars().all(|c| c.is_ascii_digit()) && m.chars().all(|c| c.is_ascii_digit()) && dd.chars().all(|c| c.is_ascii_digit()) {
        Some(format!("{y}/{m}/{dd}"))
    } else {
        None
    }
}

fn seg_path(device: &str, seg: &str) -> Option<String> {
    let day = day_of(seg)?;
    Some(format!("devices/{device}/segments/{day}/{seg}.enc"))
}

fn sum_path(device: &str, file: &str) -> Option<String> {
    let day = day_of(file)?;
    Some(format!("devices/{device}/summaries/{day}/{file}.enc"))
}

/// 录音、转写、停留点、配置这些块：普通同步跳过，由 beayy-remote 单独处理
pub fn is_special(device: &str, name: &str) -> bool {
    device == "account" || ["audio.", "transcript.", "places."].iter().any(|p| name.starts_with(p))
}

fn named_path(device: &str, name: &str) -> String {
    format!("named/{device}/{name}.enc")
}

// ---------- 状态 ----------

fn state_path(root: &Path) -> PathBuf {
    root.join("sync").join("state.json")
}

#[derive(Default)]
struct State {
    /// "设备/块名" → [大小, 修改时间秒]
    up: BTreeMap<String, (u64, u64)>,
    /// 远程路径 → ETag
    etags: BTreeMap<String, String>,
    /// 每台设备已经列到哪一天（YYYY-MM-DD）
    last_day: BTreeMap<String, String>,
    /// 同步来的设备（不上传）
    remote: BTreeSet<String>,
    raw: Map<String, Value>,
}

fn read_state(root: &Path) -> State {
    let raw: Map<String, Value> = fs::read_to_string(state_path(root)).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default();
    let up = raw
        .get("up")
        .and_then(Value::as_object)
        .map(|m| m.iter().filter_map(|(k, v)| Some((k.clone(), (v.get(0)?.as_u64()?, v.get(1)?.as_u64()?)))).collect())
        .unwrap_or_default();
    let etags = raw.get("etags").and_then(Value::as_object).map(|m| m.iter().filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_string()))).collect()).unwrap_or_default();
    let last_day = raw.get("last_day").and_then(Value::as_object).map(|m| m.iter().filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_string()))).collect()).unwrap_or_default();
    let remote = raw.get("remote").and_then(Value::as_array).map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect()).unwrap_or_default();
    State { up, etags, last_day, remote, raw }
}

fn write_state(root: &Path, s: &State) {
    let mut raw = s.raw.clone();
    raw.insert("up".into(), Value::Object(s.up.iter().map(|(k, (a, b))| (k.clone(), json!([a, b]))).collect()));
    raw.insert("etags".into(), Value::Object(s.etags.iter().map(|(k, v)| (k.clone(), json!(v))).collect()));
    raw.insert("last_day".into(), Value::Object(s.last_day.iter().map(|(k, v)| (k.clone(), json!(v))).collect()));
    raw.insert("remote".into(), json!(s.remote));
    let _ = fs::create_dir_all(root.join("sync"));
    let tmp = root.join("sync").join("state.json.tmp");
    if fs::write(&tmp, serde_json::to_vec_pretty(&Value::Object(raw)).unwrap_or_default()).is_ok() {
        let _ = fs::rename(tmp, state_path(root));
    }
}

/// 给页面看的同步状态
pub fn status(root: &Path) -> Value {
    let c = load(root);
    let s = read_state(root);
    json!({
        "configured": c.is_some(),
        "server": c.as_ref().map(|c| c.dav.base.clone()),
        "user": c.as_ref().map(|c| c.dav.user.clone()),
        "path": c.as_ref().map(|c| c.dav.root.clone()),
        "key": c.as_ref().map(|c| recovery_code_of(&c.key)),
        "last": s.raw.get("last"),
        "last_error": s.raw.get("last_error"),
        "blocked_until": s.raw.get("blocked_until"),
        "uploaded": s.up.len(),
        "remote_devices": remote_set(root),
        "progress": progress(),
    })
}

/// 本机传上去的块数：(设备数, 分段块, 摘要块, 改名块)。设置「数据」页用，不额外发请求
pub fn uploaded_counts(root: &Path) -> (usize, usize, usize, usize) {
    let st = read_state(root);
    let mut devices = BTreeSet::new();
    let (mut segs, mut sums, mut names) = (0, 0, 0);
    for k in st.up.keys() {
        let Some((d, n)) = k.split_once('/') else { continue };
        devices.insert(d.to_string());
        if n == "names" {
            names += 1;
        } else if n.starts_with(SUM) {
            sums += 1;
        } else {
            segs += 1;
        }
    }
    (devices.len(), segs, sums, names)
}

/// 哪些设备是同步来的（设备页标「经同步」）
pub fn remote_set(root: &Path) -> BTreeSet<String> {
    let mut s = read_state(root).remote;
    if let Ok(it) = fs::read_dir(root.join("devices")) {
        for e in it.flatten() {
            if e.path().join(SYNCED).is_file() {
                s.insert(e.file_name().to_string_lossy().to_string());
            }
        }
    }
    s
}

fn is_remote(root: &Path, st: &State, d: &str) -> bool {
    st.remote.contains(d) || root.join("devices").join(d).join(SYNCED).is_file()
}

// ---------- 设备改名 ----------

fn read_names(p: &Path) -> Map<String, Value> {
    fs::read_to_string(p).ok().and_then(|t| serde_json::from_str::<Value>(&t).ok()).and_then(|v| v.as_object().cloned()).unwrap_or_default()
}

/// 各设备的自定义名字（所有设备上改过的，按改名时刻取最新）
pub fn device_names(root: &Path) -> BTreeMap<String, String> {
    let mut best: BTreeMap<String, (i64, String)> = BTreeMap::new();
    let mut files = vec![root.join(NAMES_FILE)];
    if let Ok(it) = fs::read_dir(root.join("devices")) {
        files.extend(it.flatten().map(|e| e.path().join(NAMES_FILE)));
    }
    for f in files {
        for (id, v) in read_names(&f) {
            let at = v["at"].as_i64().unwrap_or(0);
            if best.get(&id).map(|b| at > b.0).unwrap_or(true) {
                best.insert(id, (at, v["name"].as_str().unwrap_or("").to_string()));
            }
        }
    }
    best.into_iter().filter(|(_, (_, n))| !n.is_empty()).map(|(id, (_, n))| (id, n)).collect()
}

/// 给一台设备改名（空＝改回默认名）。写在本机的改名表里，下一轮同步给别的设备
pub fn rename_device(root: &Path, id: &str, name: &str) -> Result<(), String> {
    let name: String = name.trim().chars().take(40).collect();
    let f = root.join(NAMES_FILE);
    let mut m = read_names(&f);
    m.insert(id.to_string(), json!({"name": name, "at": chrono::Utc::now().timestamp_millis()}));
    fs::write(&f, serde_json::to_vec_pretty(&Value::Object(m)).unwrap_or_default()).map_err(|e| e.to_string())
}

/// 数据密钥的 base32（等同旧版的恢复码）：换电脑时手工抄过去的备份手段
pub fn recovery_code_of(key: &[u8; 32]) -> String {
    const B32: &[u8; 32] = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789";
    let (mut bits, mut n, mut out) = (0u32, 0u32, String::new());
    for &b in key {
        bits = (bits << 8) | b as u32;
        n += 8;
        while n >= 5 {
            out.push(B32[((bits >> (n - 5)) & 31) as usize] as char);
            n -= 5;
        }
    }
    if n > 0 {
        out.push(B32[((bits << (5 - n)) & 31) as usize] as char);
    }
    out.as_bytes().chunks(4).map(|c| std::str::from_utf8(c).unwrap()).collect::<Vec<_>>().join("-")
}

/// 「继续回填更早」：把每台远端设备的下载游标往前推 days 天，下一轮从那里接着下。
/// 已经下过的块靠 ETag 表跳过，所以往回推不会重复下载。返回动了多少台设备。
pub fn rewind(root: &Path, days: i64) -> Result<usize, String> {
    let c = load(root).ok_or("这台电脑还没开同步")?;
    let mut dav = Dav::new(c.dav.clone());
    let devs = list_devices(&mut dav);
    let mut st = read_state(root);
    let mut n = 0;
    for d in devs {
        if !safe_name(&d) {
            continue;
        }
        let cur = st.last_day.get(&d).cloned().unwrap_or_else(now_day);
        let base = chrono::NaiveDate::parse_from_str(&cur, "%Y-%m-%d").unwrap_or_else(|_| chrono::Utc::now().date_naive());
        let target = base - chrono::Duration::days(days);
        st.last_day.insert(d, target.format("%Y-%m-%d").to_string());
        n += 1;
    }
    write_state(root, &st);
    Ok(n)
}

// ---------- 进度 ----------

static PHASE: Mutex<&'static str> = Mutex::new("");
static DONE: AtomicUsize = AtomicUsize::new(0);
static TOTAL: AtomicUsize = AtomicUsize::new(0);
/// 最近一次「有进展」的时刻（毫秒）。调度那边靠它判断一轮是不是卡死了
static LAST_TICK: AtomicI64 = AtomicI64::new(0);

fn touch() {
    LAST_TICK.store(now_ms(), Ordering::Relaxed);
}

/// 最近一次有进展的时刻（毫秒），0 表示还没跑过
pub fn heartbeat_ms() -> i64 {
    LAST_TICK.load(Ordering::Relaxed)
}

fn set_phase(phase: &'static str, total: usize) {
    *PHASE.lock().unwrap() = phase;
    DONE.store(0, Ordering::Relaxed);
    TOTAL.store(total, Ordering::Relaxed);
    touch();
}

pub fn progress() -> Value {
    json!({"phase": *PHASE.lock().unwrap(), "done": DONE.load(Ordering::Relaxed), "total": TOTAL.load(Ordering::Relaxed)})
}

pub struct Report {
    pub uploaded: usize,
    pub downloaded: usize,
    pub errors: Vec<String>,
}

pub fn sync_once(root: &Path, local_device: &str) -> Option<Report> {
    let r = sync_round(root, local_device, true);
    set_phase("", 0);
    r
}

pub fn sync_download_only(root: &Path, local_device: &str) -> Option<Report> {
    let r = sync_round(root, local_device, false);
    set_phase("", 0);
    r
}

// ---------- 一轮同步 ----------

fn now_day() -> String {
    chrono::Utc::now().format("%Y-%m-%d").to_string()
}

fn sync_round(root: &Path, local_device: &str, upload: bool) -> Option<Report> {
    touch();
    let c = load(root)?;
    let mut dav = Dav::new(c.dav.clone());
    let mut st = read_state(root);
    let mut errors = vec![];
    let mut uploaded = 0;
    let mut downloaded = 0;

    // 1. 上传：本机设备 ＋ 本机读到的 iPhone（同步来的不传）
    if upload {
        let mut todo: Vec<(String, String, PathBuf, (u64, u64))> = vec![];
        let devs = fs::read_dir(root.join("devices")).map(|r| r.filter_map(|e| e.ok()).collect::<Vec<_>>()).unwrap_or_default();
        for dev in devs {
            let d = dev.file_name().to_string_lossy().to_string();
            let mine = d == local_device || (d.starts_with("iphone-") && !is_remote(root, &st, &d));
            if !mine || !safe_name(&d) || !dev.path().is_dir() {
                continue;
            }
            let segs = fs::read_dir(dev.path().join("segments")).map(|r| r.filter_map(|e| e.ok()).collect::<Vec<_>>()).unwrap_or_default();
            for seg in segs {
                let name = seg.file_name().to_string_lossy().to_string();
                let f = seg.path().join("events.jsonl");
                let Ok(meta) = fs::metadata(&f) else { continue };
                if !safe_name(&name) || !sealed_long_ago(&name) {
                    continue;
                }
                let mtime = meta.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map(|d| d.as_secs()).unwrap_or(0);
                let sig = (meta.len(), mtime);
                if st.up.get(&format!("{d}/{name}")) != Some(&sig) {
                    todo.push((d.clone(), name, f, sig));
                }
            }
        }
        // 本机写的 10 分钟摘要
        for f in fs::read_dir(root.join("summaries")).ok().map(|r| r.filter_map(|e| e.ok()).collect::<Vec<_>>()).unwrap_or_default() {
            let file = f.file_name().to_string_lossy().to_string();
            let name = format!("{SUM}{file}");
            if !file.ends_with("-memory-summary.md") || !safe_name(&name) {
                continue;
            }
            let Ok(meta) = f.metadata() else { continue };
            let mtime = meta.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map(|d| d.as_secs()).unwrap_or(0);
            let sig = (meta.len(), mtime);
            if st.up.get(&format!("{local_device}/{name}")) != Some(&sig) {
                todo.push((local_device.to_string(), name, f.path(), sig));
            }
        }
        // 本机的设备改名表：每变一次传一份只追加的小块
        if let Some(meta) = fs::metadata(root.join(NAMES_FILE)).ok() {
            let mtime = meta.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map(|d| d.as_secs()).unwrap_or(0);
            let sig = (meta.len(), mtime);
            if st.up.get(&format!("{local_device}/names")) != Some(&sig) {
                todo.push((local_device.to_string(), "names".to_string(), root.join(NAMES_FILE), sig));
            }
        }

        todo.sort_by(|x, y| (&x.0, &x.1).cmp(&(&y.0, &y.1)));
        set_phase("upload", todo.len());
        for (d, name, path, sig) in todo {
            let r = (|| -> Result<(), String> {
                let plain = fs::read(&path).map_err(|e| e.to_string())?;
                let blob = seal(&c, &d, &name, &plain)?;
                let remote = if name == "names" {
                    let at = chrono::Utc::now().timestamp_millis();
                    format!("devices/{d}/names/{at}.enc")
                } else if let Some(file) = name.strip_prefix(SUM) {
                    sum_path(&d, file).ok_or_else(|| format!("摘要名不合法：{file}"))?
                } else {
                    seg_path(&d, &name).ok_or_else(|| format!("分段名不合法：{name}"))?
                };
                let dir = remote.rsplit_once('/').map(|(d, _)| d.to_string()).unwrap_or_default();
                dav.mkcol_all(&dir).map_err(|e| e.to_string())?;
                dav.put(&remote, &blob).map_err(|e| e.to_string())
            })();
            DONE.fetch_add(1, Ordering::Relaxed);
            touch();
            match r {
                Ok(()) => {
                    st.up.insert(format!("{d}/{name}"), sig);
                    uploaded += 1;
                }
                Err(e) => {
                    if let Some(d) = dav.blocked_for() {
                        errors.push(format!("被限流，{} 分钟后再试", (d.as_secs() + 59) / 60));
                        break;
                    }
                    if errors.len() < 5 {
                        errors.push(format!("上传 {d}/{name}：{e}"));
                    }
                    if e.contains("限流") {
                        break;
                    }
                }
            }
        }
        write_state(root, &st);
    }

    // 2. 下载：别的设备的
    let devs = list_devices(&mut dav);
    // 网盘上已经没有的设备，留着它的下载游标没意义（旧版还会把 devices 目录自己当成一台设备）。
    // 但列设备失败时 devs 是空的，那种情况一个字都不能清，否则下次会把整个历史重新下一遍
    if !devs.is_empty() {
        st.last_day.retain(|k, _| devs.iter().any(|d| d == k));
    }
    for d in devs {
        if d == local_device || !safe_name(&d) {
            continue;
        }
        // 本机已经有这个目录、又不是同步来的：那是本机自己读到的 iPhone，不算「别的设备」
        let local_dir = root.join("devices").join(&d);
        if local_dir.exists() && !is_remote(root, &st, &d) {
            continue;
        }
        downloaded += pull_names(root, &mut dav, &c, &mut st, &d, &mut errors);
        let from = st.last_day.get(&d).cloned().unwrap_or_else(|| now_day());
        for day in days_between(&from, &now_day()) {
            if downloaded >= MAX_DOWNLOAD_PER_ROUND {
                break;
            }
            let n = pull_day(root, &mut dav, &c, &mut st, &d, &day, &mut errors)?;
            downloaded += n;
            st.last_day.insert(d.clone(), day.clone());
            write_state(root, &st);
        }
    }

    Some(finish(root, st, uploaded, downloaded, errors))
}

/// 分段是否已经封口（开始时刻 + 10 分钟 + 余量 已经过去）
fn sealed_long_ago(seg: &str) -> bool {
    let Ok(t) = chrono::NaiveDateTime::parse_from_str(seg, "%Y-%m-%dT%H-%M-%SZ") else {
        return true;
    };
    (chrono::Utc::now() - t.and_utc()).num_seconds().max(0) as u64 > SEAL_AFTER_SECS
}

/// from..=to 的所有日期（YYYY-MM-DD）
fn days_between(from: &str, to: &str) -> Vec<String> {
    let parse = |s: &str| chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d").ok();
    let (Some(mut d), Some(end)) = (parse(from), parse(to)) else { return vec![to.to_string()] };
    let mut out = vec![];
    while d <= end && out.len() < 400 {
        out.push(d.format("%Y-%m-%d").to_string());
        let Some(next) = d.succ_opt() else { break };
        d = next;
    }
    out
}

/// 列一台设备一天的目录，下载没见过的块
/// 拉一台设备的改名块（devices/<d>/names/*.enc，只追加，每个都并进来）
fn pull_names(root: &Path, dav: &mut Dav, c: &Config, st: &mut State, d: &str, errors: &mut Vec<String>) -> usize {
    let entries = match dav.list(&format!("devices/{d}/names")) {
        Ok(v) => v,
        Err(e) => {
            if errors.len() < 10 {
                errors.push(format!("列 {d} 的改名块：{e}"));
            }
            return 0;
        }
    };
    let mut n = 0;
    for e in entries {
        if e.is_dir || !e.path.ends_with(".enc") {
            continue;
        }
        let known = match &e.etag {
            Some(t) => st.etags.get(&e.path).map(|old| old == t).unwrap_or(false),
            None => false,
        };
        if known {
            continue;
        }
        let Ok(Some(blob)) = dav.get(&e.path) else { continue };
        let file = e.path.rsplit('/').next().unwrap_or("").trim_end_matches(".enc");
        touch();
        if let Ok(plain) = open(c, d, "names", &blob) {
            // 和本机已有的一份合并（同一台设备多份改名块，按 at 取最新由 device_names() 负责）
            let _ = merge_names(root, d, &plain);
            if let Some(t) = e.etag {
                st.etags.insert(e.path.clone(), t);
            }
            let _ = file;
            n += 1;
        }
    }
    n
}

/// 把网盘上下来的改名表并进 devices/<设备>/device_names.json
fn merge_names(root: &Path, d: &str, plain: &[u8]) -> Result<(), String> {
    let got: Map<String, Value> = serde_json::from_slice(plain).map_err(|e| e.to_string())?;
    let dev = root.join("devices").join(d);
    fs::create_dir_all(&dev).map_err(|e| e.to_string())?;
    let _ = fs::write(dev.join(SYNCED), "");
    let f = dev.join(NAMES_FILE);
    let mut mine = read_names(&f);
    for (id, v) in got {
        let at = v["at"].as_i64().unwrap_or(0);
        let keep = mine.get(&id).and_then(|x| x["at"].as_i64()).map(|old| old >= at).unwrap_or(false);
        if !keep {
            mine.insert(id, v);
        }
    }
    fs::write(&f, serde_json::to_vec_pretty(&Value::Object(mine)).unwrap_or_default()).map_err(|e| e.to_string())
}

fn pull_day(root: &Path, dav: &mut Dav, c: &Config, st: &mut State, d: &str, day: &str, errors: &mut Vec<String>) -> Option<usize> {
    let (y, m, dd) = {
        let mut it = day.split('-');
        (it.next()?.to_string(), it.next()?.to_string(), it.next()?.to_string())
    };
    let mut n = 0;
    for (kind, entries) in [
        ("segments", dav.list(&format!("devices/{d}/segments/{y}/{m}/{dd}"))),
        ("summaries", dav.list(&format!("devices/{d}/summaries/{y}/{m}/{dd}"))),
    ] {
        let entries = match entries {
            Ok(v) => v,
            Err(e) => {
                if errors.len() < 10 {
                    errors.push(format!("列 {d} {day} {kind}：{e}"));
                }
                if dav.blocked_for().is_some() {
                    return Some(n);
                }
                continue;
            }
        };
        if kind == "segments" {
            set_phase("download", entries.len());
        }
        for e in entries {
            touch();
            if n >= MAX_DOWNLOAD_PER_ROUND {
                return Some(n);
            }
            if e.is_dir || !e.path.ends_with(".enc") {
                continue;
            }
            let known = match &e.etag {
                Some(t) => st.etags.get(&e.path).map(|old| old == t).unwrap_or(false),
                None => false,
            };
            if known {
                continue;
            }
            let blob = match dav.get(&e.path) {
                Ok(Some(b)) => b,
                Ok(None) => continue,
                Err(err) => {
                    if errors.len() < 10 {
                        errors.push(format!("下载 {}：{err}", e.path));
                    }
                    continue;
                }
            };
            // devices/<d>/segments/.../<seg>.enc → 块名；summaries → sum.<file>
            let file = e.path.rsplit('/').next().unwrap_or("").trim_end_matches(".enc");
            let name = if kind == "summaries" { format!("{SUM}{file}") } else { file.to_string() };
            match open(c, d, &name, &blob).and_then(|plain| store(root, d, &name, plain)) {
                Ok(()) => {
                    st.remote.insert(d.to_string());
                    if let Some(t) = e.etag {
                        st.etags.insert(e.path.clone(), t);
                    }
                    n += 1;
                    DONE.fetch_add(1, Ordering::Relaxed);
                }
                Err(err) => {
                    if errors.len() < 10 {
                        errors.push(format!("存 {}：{err}", e.path));
                    }
                }
            }
        }
    }
    Some(n)
}

fn finish(root: &Path, mut st: State, uploaded: usize, downloaded: usize, errors: Vec<String>) -> Report {
    st.raw.insert("last".into(), json!(chrono::Utc::now().to_rfc3339()));
    st.raw.insert("last_error".into(), if errors.is_empty() { Value::Null } else { json!(errors.first().cloned().unwrap_or_default()) });
    write_state(root, &st);
    Report { uploaded, downloaded, errors }
}

/// 网盘上有哪些设备目录
fn list_devices(dav: &mut Dav) -> Vec<String> {
    list_all_devices(dav).unwrap_or_default()
}

fn list_all_devices(dav: &mut Dav) -> Result<Vec<String>, DavError> {
    Ok(dav
        .list("devices")?
        .into_iter()
        .filter(|e| e.is_dir)
        // Depth:1 会把 devices 这个目录自己也列出来（href 就是它），不能当成一台设备；
        // 只认「devices/<设备名>」这一层的，别的一概不算
        .filter_map(|e| match e.path.rsplit_once('/') {
            Some(("devices", name)) if !name.is_empty() && !name.contains('/') => Some(name.to_string()),
            _ => None,
        })
        .collect())
}

// ---------- 录音、转写、停留点、配置这些块 ----------

fn logged_in(root: &Path) -> Result<Config, String> {
    load(root).ok_or_else(|| "这台电脑还没开同步".to_string())
}

/// 加密后传一块（设备可以是 account，用来放配置）
pub fn put_named(root: &Path, device: &str, name: &str, plain: &[u8]) -> Result<(), String> {
    let c = logged_in(root)?;
    if !safe_name(device) || !safe_name(name) {
        return Err(format!("块名不合法：{device}/{name}"));
    }
    let mut dav = Dav::new(c.dav.clone());
    let path = named_path(device, name);
    dav.mkcol_all("named").map_err(|e| e.to_string())?;
    dav.mkcol_all(&format!("named/{device}")).map_err(|e| e.to_string())?;
    let blob = seal(&c, device, name, plain)?;
    dav.put(&path, &blob).map_err(|e| e.to_string())
}

/// 取一块并解开；网盘上没有返回 None
pub fn get_named(root: &Path, device: &str, name: &str) -> Result<Option<Vec<u8>>, String> {
    let c = logged_in(root)?;
    let mut dav = Dav::new(c.dav.clone());
    let blob = dav.get(&named_path(device, name)).map_err(|e| e.to_string())?;
    match blob {
        Some(b) => open(&c, device, name, &b).map(Some),
        None => Ok(None),
    }
}

pub fn delete_named(root: &Path, device: &str, name: &str) -> Result<(), String> {
    let c = logged_in(root)?;
    let mut dav = Dav::new(c.dav.clone());
    dav.delete(&named_path(device, name)).map_err(|e| e.to_string())
}

/// 按块名前缀列（[{device, segment, size, updated}]）。since 已无用，保留参数是为了不动调用方
pub fn list_named(root: &Path, prefix: &str, _since: i64) -> Result<Vec<Value>, String> {
    let c = logged_in(root)?;
    let mut dav = Dav::new(c.dav.clone());
    let mut out = vec![];
    for dev in list_devices(&mut dav) {
        if !safe_name(&dev) {
            continue;
        }
        let entries = match dav.list(&format!("named/{dev}")) {
            Ok(v) => v,
            Err(_) => continue,
        };
        for e in entries {
            let file = e.path.rsplit('/').next().unwrap_or("").trim_end_matches(".enc");
            if !file.starts_with(prefix) {
                continue;
            }
            out.push(json!({
                "device": dev,
                "segment": file,
                "size": e.len.unwrap_or(0),
                "updated": e.modified.unwrap_or(0) * 1000,
            }));
        }
    }
    Ok(out)
}

// ---------- 下载来的块写到哪 ----------

fn store(root: &Path, d: &str, n: &str, plain: Vec<u8>) -> Result<(), String> {
    let dev = root.join("devices").join(d);
    fs::create_dir_all(&dev).map_err(|e| e.to_string())?;
    let _ = fs::write(dev.join(SYNCED), "");
    if let Some(file) = n.strip_prefix(SUM) {
        let dir = dev.join("summaries");
        fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        return fs::write(dir.join(file), plain).map_err(|e| e.to_string());
    }
    // 分段：devices/<设备>/segments/<分段>/events.jsonl
    let dir = dev.join("segments").join(n);
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    fs::write(dir.join("events.jsonl"), plain).map_err(|e| e.to_string())
}

/// 改名块：别的设备传上来的改名表，存到 devices/<设备>/device_names.json
pub fn store_names(root: &Path, d: &str, plain: Vec<u8>) -> Result<(), String> {
    let dev = root.join("devices").join(d);
    fs::create_dir_all(&dev).map_err(|e| e.to_string())?;
    let _ = fs::write(dev.join(SYNCED), "");
    fs::write(dev.join(NAMES_FILE), plain).map_err(|e| e.to_string())
}

pub fn now_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}
