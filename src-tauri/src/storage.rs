//! 设置「数据」页：数据存在哪三个地方（本机、Cloudflare 同步服务、转写服务），各存了什么、多大、留多久。
//! 方案见 报告/方案_20261021_录音与存储.md。网页开着这一页时每分钟取一次。

use beayy_core::{data_root, default_root};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::Path;

fn dir_size(p: &Path) -> u64 {
    let Ok(rd) = std::fs::read_dir(p) else { return std::fs::metadata(p).map(|m| m.len()).unwrap_or(0) };
    rd.filter_map(|e| e.ok())
        .map(|e| if e.file_type().map(|t| t.is_dir()).unwrap_or(false) { dir_size(&e.path()) } else { e.metadata().map(|m| m.len()).unwrap_or(0) })
        .sum()
}

/// 本机：按用途分几类
fn local(root: &Path) -> Value {
    let mut cats: BTreeMap<&str, u64> = BTreeMap::new();
    for e in std::fs::read_dir(root.join("devices")).map(|r| r.filter_map(|e| e.ok()).collect::<Vec<_>>()).unwrap_or_default() {
        let n = e.file_name().to_string_lossy().to_string();
        let k = if n.starts_with("watch-") { "watch" } else if n.starts_with("iphone-") { "phone" } else { "computer" };
        *cats.entry(k).or_default() += dir_size(&e.path());
    }
    let total = dir_size(root);
    let summaries = dir_size(&root.join("summaries"));
    let places = dir_size(&root.join("places"));
    let known: u64 = cats.values().sum::<u64>() + summaries + places;
    let row = |key: &str, name: &str, bytes: u64, keep: &str| json!({"key": key, "name": name, "bytes": bytes, "keep": keep});
    json!({
        "path": root.to_string_lossy(),
        "total": total,
        "items": [
            row("computer", "电脑记录", *cats.get("computer").unwrap_or(&0), "长期"),
            row("summaries", "10 分钟摘要", summaries, "长期"),
            row("phone", "手机使用和停留点", *cats.get("phone").unwrap_or(&0), "长期"),
            row("watch", "对话转写", *cats.get("watch").unwrap_or(&0), "长期"),
            row("places", "地点缓存", places, "长期"),
            row("other", "其他", total.saturating_sub(known), "长期"),
        ],
    })
}

/// 网盘（坚果云）这一侧：从本机的上传记录数出「我传了多少块」。
/// 不去逐个 PROPFIND 统计大小——那要成百上千次请求，会把坚果云的次数额度吃光；
/// 真实占用请看坚果云网页版「我的文件」里的 `/Beayy`。
fn cloud(root: &Path) -> Value {
    let Some(c) = beayy_sync::load(root) else {
        return json!({"error": "这台电脑还没连同步"});
    };
    let (devices, segs, sums, names) = beayy_sync::uploaded_counts(root);
    let row = |key: &str, name: &str, count: usize, keep: &str| json!({"key": key, "name": name, "count": count, "bytes": Value::Null, "oldest": Value::Null, "keep": keep});
    let items = vec![
        row("segment", "电脑和手机记录", segs, "长期"),
        row("summary", "10 分钟摘要", sums, "长期"),
        row("names", "设备改名", names, "长期"),
        row("device", "设备目录", devices, "长期"),
    ];
    json!({
        "server": c.dav.base,
        "path": c.dav.root,
        "user": c.dav.user,
        "total": segs + sums,
        "items": items,
        "note": "这里的块数是本机传上去的数量；实际占多少空间请看坚果云网页版",
    })
}

/// 转写服务：这个账号排队、在转的任务
fn transcribe(root: &Path) -> Value {
    let server = beayy_remote::cloud::transcribe_server();
    if beayy_sync::load(root).is_none() {
        return json!({"server": server, "disabled": true, "error": "录音转写已停用（同步改成坚果云后不再经过官方服务）"});
    }
    match beayy_remote::cloud::transcribe_usage(root) {
        Ok(v) => json!({"server": server, "jobs": v["jobs"], "bytes": v["bytes"], "keep": "音频转完就删，结果取走就删，没取走的最多 7 天"}),
        Err(e) => json!({"server": server, "error": e}),
    }
}

#[cfg_attr(not(beayy_mobile), tauri::command)]
pub async fn storage_stats() -> Value {
    let root = data_root();
    let repo = crate::data::read_settings_raw().get("repo_path").and_then(|v| v.as_str()).map(|s| s.replace('~', &std::env::var("HOME").unwrap_or_default()));
    let repo = repo.filter(|r| Path::new(r).join("raw").is_dir()).map(|r| json!({"path": r, "bytes": dir_size(&Path::new(&r).join("raw")), "keep": "长期（git 历史）"}));
    json!({
        "local": local(&root),
        "cloud": cloud(&root),
        "transcribe": transcribe(&root),
        "repo": repo,
        "default_root": default_root().to_string_lossy(),
        "at": chrono::Utc::now().timestamp_millis(),
    })
}
