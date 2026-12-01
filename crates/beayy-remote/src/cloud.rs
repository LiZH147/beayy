//! 录音和停留点走账号同步（方案见 报告/方案_20261021_录音与存储.md）：手机把加密的录音（`audio.<段 id>`）、
//! 每天的停留点（`places.<日>`）传到同步服务；电脑每 2 分钟一轮（列表接口很便宜，停留点早点到）：
//! 1. 推 `account/config.json`（转写服务地址、高德 Key）给手机，内容变了才传；
//! 2. 拉有更新的停留点，写成 `place.visit` 事件；
//! 3. 别的电脑转好的 `transcript.*` 拉下来；还没转的录音按时间顺序交转写服务，结果写成 `speech.*` 事件、再传 `transcript.<段 id>`；
//! 4. 转好超过 7 天的录音块删掉（没转的服务器 30 天兜底删）。
//! 转写服务用同步服务发的票据认账号（拿不到同步令牌）；本人声纹在 `account/voiceprint.json`，当天他人的质心存本机
//! `<数据根>/cloud/speakers/<日>.json`，按时间顺序一段段交、带上、拿回，「他人N」在同一天里一致。

use crate::{parse_places, parse_transcripts, Relay};
use base64::Engine;
use beayy_core::default_root;
use chrono::{DateTime, Local, Utc};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// 转好的录音在同步服务上再留几天
pub const AUDIO_KEEP_DAYS: i64 = 7;
/// 一段转写最多等多久（排队＋转）
const JOB_WAIT: Duration = Duration::from_secs(15 * 60);
/// 同一段转失败几次就不再交（坏文件）。录音转写停用后暂时没有调用点
#[allow(dead_code)]
const MAX_FAILS: u64 = 3;
/// 解析事件时的来源名（设备名都带编号，用不上服务器地址）
const SOURCE: &str = "sync";

fn settings() -> Map<String, Value> {
    fs::read_to_string(default_root().join("settings.json")).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default()
}

/// 转写服务地址：设置里的 transcribe_server，没填用官方的
pub fn transcribe_server() -> String {
    settings()
        .get("transcribe_server")
        .and_then(Value::as_str)
        .map(|s| s.trim().trim_end_matches('/').to_string())
        .filter(|s| s.starts_with("https://") || s.starts_with("http://"))
        .unwrap_or_else(|| beayy_core::DEFAULT_TRANSCRIBE.to_string())
}

/// 本人在转写里的名字：设置里的 speaker_name，没填叫「我」
pub fn speaker_name() -> String {
    settings().get("speaker_name").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).unwrap_or("我").chars().take(20).collect()
}

fn dir(root: &Path) -> PathBuf {
    root.join("cloud")
}

fn read_state(root: &Path) -> Map<String, Value> {
    fs::read_to_string(dir(root).join("state.json")).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default()
}

fn write_state(root: &Path, st: &Map<String, Value>) {
    let _ = fs::create_dir_all(dir(root));
    let _ = fs::write(dir(root).join("state.json"), serde_json::to_vec_pretty(st).unwrap_or_default());
}

fn agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .proxy(None)
        .tls_config(beayy_core::tls())
        .timeout_global(Some(Duration::from_secs(120)))
        .http_status_as_error(false)
        .build()
        .into()
}

#[derive(Default, Debug)]
pub struct CloudNote {
    pub places: usize,
    pub transcribed: usize,
    pub fetched: usize,
    pub deleted: usize,
    /// 还没转的录音段数
    pub waiting: usize,
    pub added: usize,
    pub errors: Vec<String>,
}

impl CloudNote {
    pub fn summary(&self) -> String {
        let mut s = format!("新增 {} 条", self.added);
        if self.transcribed > 0 {
            s += &format!("，转写 {} 段", self.transcribed);
        }
        if self.waiting > 0 {
            s += &format!("，还有 {} 段等转写", self.waiting);
        }
        if let Some(e) = self.errors.first() {
            s += &format!("；{e}");
        }
        s
    }
}

/// 转写票据：快到期（5 分钟内）再取新的
#[allow(dead_code)]
struct Ticket(Option<(String, i64)>);

#[allow(dead_code)]
impl Ticket {
    fn get(&mut self, root: &Path) -> Result<String, String> {
        let now = Utc::now().timestamp_millis();
        if let Some((t, exp)) = &self.0 {
            if *exp - now > 300_000 {
                return Ok(t.clone());
            }
        }
        let _ = root;
        Err("转写服务跟着旧账号体系一起停用了：录音转写暂不可用".to_string())
    }
}

/// 一轮。没登录账号返回 Ok（什么都不做）；budget 用完就把剩下的录音留到下一轮
pub fn round(relay: &mut Relay, root: &Path, budget: Duration) -> Result<CloudNote, String> {
    if beayy_sync::load(root).is_none() {
        return Err("没登录账号".into());
    }
    let t0 = Instant::now();
    let mut st = read_state(root);
    let mut note = CloudNote::default();
    // 配置以电脑为准：电脑推，手机拉（手机本地没有高德 Key，推了会盖掉电脑的）
    #[cfg(not(target_os = "ios"))]
    if let Err(e) = push_config(root, &mut st) {
        note.errors.push(format!("传配置：{e}"));
    }
    #[cfg(target_os = "ios")]
    if let Err(e) = pull_config(root) {
        note.errors.push(format!("取配置：{e}"));
    }
    // 停留点：有更新的那几天整天拉
    let seen_places = st.get("places").and_then(Value::as_object).cloned().unwrap_or_default();
    let mut places = seen_places.clone();
    for it in beayy_sync::list_named(root, "places.", 0)? {
        let (d, n, up) = (it["device"].as_str().unwrap_or(""), it["segment"].as_str().unwrap_or(""), it["updated"].as_i64().unwrap_or(0));
        let k = format!("{d}/{n}");
        if seen_places.get(&k).and_then(Value::as_i64) == Some(up) {
            continue;
        }
        match beayy_sync::get_named(root, d, n) {
            Ok(Some(b)) => {
                note.added += relay.ingest(root, parse_places(&String::from_utf8_lossy(&b), SOURCE));
                note.places += 1;
                places.insert(k, json!(up));
            }
            Ok(None) => {}
            Err(e) => note.errors.push(format!("拉停留点 {n}：{e}")),
        }
    }
    st.insert("places".into(), Value::Object(places));
    write_state(root, &st);

    // ---------- 手表录音与转写：按需求停用 ----------
    // 原来的三步（保留在这里，要恢复时照着接回来）：
    //   1. list_named("transcript.") → get_named → parse_transcripts → relay.ingest：把别的电脑转好的转写拉下来；
    //   2. list_named("audio.") → 按时间顺序逐段 get_named → 交转写服务 → put_named("transcript.<段>")；
    //   3. 转好超过 AUDIO_KEEP_DAYS 天的录音块 delete_named 掉。
    // 为什么停：录音块是这里面唯一能撑爆额度的东西（16～32 kbps 全天录音，一月 1.6～3.3 GB），
    // 换成坚果云 WebDAV 之后 1 GB/月 的免费额度扛不住。相关函数（Ticket / transcribe_one / voiceprint /
    // speakers_path / transcribe_usage / AUDIO_KEEP_DAYS）都还在，只是没有调用点，留着以后恢复。
    let _ = (budget, t0);

    Ok(note)
}

/// 推给手机的配置：转写服务地址、高德 Key。内容变了才传
#[cfg(not(target_os = "ios"))]
fn push_config(root: &Path, st: &mut Map<String, Value>) -> Result<(), String> {
    // 地图用官方的：不推 Key，手机也经同步服务中转
    let official_map = settings().get("map_mode").and_then(Value::as_str).map(|m| m == "official").unwrap_or_else(|| beayy_core::secret_get("amap_key").is_none());
    let cfg = json!({"v": 1, "transcribe_server": transcribe_server(), "map_mode": if official_map { "official" } else { "custom" },
        "amap_key": if official_map { None } else { beayy_core::secret_get("amap_key") }});
    let sig = format!("{:x}", fnv(&cfg.to_string()));
    if st.get("config_sig").and_then(Value::as_str) == Some(sig.as_str()) {
        return Ok(());
    }
    let mut body = cfg;
    body["updated"] = json!(Utc::now().timestamp_millis());
    beayy_sync::put_named(root, "account", "config.json", body.to_string().as_bytes())?;
    st.insert("config_sig".into(), json!(sig));
    write_state(root, st);
    Ok(())
}

/// 手机：取电脑推的配置，高德 Key 存进本机（地名、候选用），转写服务地址写进设置
#[cfg(target_os = "ios")]
fn pull_config(root: &Path) -> Result<(), String> {
    let Some(b) = beayy_sync::get_named(root, "account", "config.json")? else { return Ok(()) };
    let v: Value = serde_json::from_slice(&b).map_err(|e| e.to_string())?;
    if let Some(k) = v["amap_key"].as_str().filter(|k| !k.is_empty()) {
        if beayy_core::secret_get("amap_key").as_deref() != Some(k) {
            beayy_core::secret_set("amap_key", k)?;
        }
    }
    if let Some(t) = v["transcribe_server"].as_str().filter(|t| !t.is_empty()) {
        let p = default_root().join("settings.json");
        let mut s: Map<String, Value> = fs::read_to_string(&p).ok().and_then(|x| serde_json::from_str(&x).ok()).unwrap_or_default();
        if s.get("transcribe_server").and_then(Value::as_str) != Some(t) {
            s.insert("transcribe_server".into(), json!(t));
            let _ = fs::write(&p, serde_json::to_vec_pretty(&s).unwrap_or_default());
        }
    }
    Ok(())
}

#[cfg(not(target_os = "ios"))]
fn fnv(s: &str) -> u64 {
    s.bytes().fold(0xcbf29ce484222325u64, |h, b| (h ^ b as u64).wrapping_mul(0x100000001b3))
}

/// 本人声纹（base64 的 float32），没录过返回 None。录音停用后暂时没有调用点
#[allow(dead_code)]
fn voiceprint(root: &Path) -> Option<String> {
    let b = beayy_sync::get_named(root, "account", "voiceprint.json").ok()??;
    let v: Value = serde_json::from_slice(&b).ok()?;
    v["embedding"].as_str().map(String::from)
}

#[allow(dead_code)]
fn speakers_path(root: &Path, day: &str) -> PathBuf {
    dir(root).join("speakers").join(format!("{day}.json"))
}

/// 交一段转写、等结果、写事件、传 transcript 块；返回新写的事件条数。录音转写停用后暂时没有调用点
#[allow(dead_code)]
fn transcribe_one(root: &Path, relay: &mut Relay, ticket: &mut Ticket, device: &str, seg: &str, me: Option<&str>) -> Result<usize, String> {
    let b = beayy_sync::get_named(root, device, &format!("audio.{seg}"))?.ok_or("同步服务上没有这段录音了")?;
    let cut = b.iter().position(|&c| c == b'\n').ok_or("录音块格式不对：缺元数据")?;
    let meta: Value = serde_json::from_slice(&b[..cut]).map_err(|_| "录音块格式不对：元数据不是 JSON")?;
    let audio = &b[cut + 1..];
    let start: DateTime<Utc> = meta["start"].as_str().and_then(|s| DateTime::parse_from_rfc3339(s).ok()).ok_or("录音块缺开始时刻")?.with_timezone(&Utc);
    let day = start.with_timezone(&Local).format("%Y-%m-%d").to_string();
    let sp = speakers_path(root, &day);
    let others: Value = fs::read_to_string(&sp).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or(json!([]));
    let server = transcribe_server();
    let ag = agent();
    let auth = format!("Ticket {}", ticket.get(root)?);
    let mut m = meta.as_object().cloned().unwrap_or_default();
    m.insert("device".into(), json!(device));
    let body = json!({
        "meta": m, "audio": base64::engine::general_purpose::STANDARD.encode(audio),
        "self": me, "self_name": speaker_name(), "others": others,
    });
    let mut r = ag.post(&format!("{server}/v2/jobs")).header("Authorization", &auth).send_json(&body).map_err(|e| format!("连不上转写服务：{e}"))?;
    let v: Value = r.body_mut().read_json().unwrap_or(Value::Null);
    if !r.status().is_success() {
        return Err(format!("转写服务返回 {} {}", r.status().as_u16(), v["detail"].as_str().unwrap_or("")));
    }
    let job = v["job"].as_str().ok_or("转写服务没给任务号")?.to_string();
    let t0 = Instant::now();
    let result = loop {
        std::thread::sleep(Duration::from_secs(3));
        let mut r = ag.get(&format!("{server}/v2/jobs/{job}")).header("Authorization", &auth).call().map_err(|e| format!("连不上转写服务：{e}"))?;
        let v: Value = r.body_mut().read_json().unwrap_or(Value::Null);
        if !r.status().is_success() {
            return Err(format!("转写服务返回 {} {}", r.status().as_u16(), v["detail"].as_str().unwrap_or("")));
        }
        match v["status"].as_str() {
            Some("done") => break v["result"].clone(),
            Some("failed") => {
                let _ = ag.delete(&format!("{server}/v2/jobs/{job}")).header("Authorization", &auth).call();
                return Err(format!("转写失败：{}", v["error"].as_str().unwrap_or("")));
            }
            _ if t0.elapsed() > JOB_WAIT => return Err("等了 15 分钟还没转完，下一轮再取".into()),
            _ => {}
        }
    };
    let rows = result["rows"].as_array().cloned().unwrap_or_default();
    let text: String = rows.iter().map(|r| format!("{r}\n")).collect();
    beayy_sync::put_named(root, device, &format!("transcript.{seg}"), text.as_bytes())?;
    if let Some(o) = result.get("others").filter(|o| o.is_array()) {
        let _ = fs::create_dir_all(sp.parent().unwrap());
        let _ = fs::write(&sp, o.to_string());
    }
    let _ = ag.delete(&format!("{server}/v2/jobs/{job}")).header("Authorization", &auth).call();
    Ok(relay.ingest(root, parse_transcripts(&text, SOURCE)))
}

/// 设置「数据」页用：本机这几样各占多少（字节）
pub fn local_sizes(root: &Path) -> BTreeMap<String, u64> {
    fn walk(p: &Path) -> u64 {
        let Ok(rd) = fs::read_dir(p) else { return fs::metadata(p).map(|m| m.len()).unwrap_or(0) };
        rd.filter_map(|e| e.ok()).map(|e| {
            let ft = e.file_type().ok();
            if ft.map(|t| t.is_dir()).unwrap_or(false) { walk(&e.path()) } else { e.metadata().map(|m| m.len()).unwrap_or(0) }
        }).sum()
    }
    let mut out = BTreeMap::new();
    for e in fs::read_dir(root).map(|r| r.filter_map(|e| e.ok()).collect::<Vec<_>>()).unwrap_or_default() {
        out.insert(e.file_name().to_string_lossy().to_string(), walk(&e.path()));
    }
    out
}

/// 转写服务上这个账号的任务（设置「数据」页用）：{jobs: {状态: 个数}, bytes, keep_days}
pub fn transcribe_usage(_root: &Path) -> Result<Value, String> {
    // 转写服务随旧账号体系一起停用；设置「数据」页据此显示「不可用」而不是报错弹窗
    Ok(json!({"jobs": {}, "bytes": 0, "keep_days": AUDIO_KEEP_DAYS, "disabled": true}))
}
