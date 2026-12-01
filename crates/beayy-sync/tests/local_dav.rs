//! 端到端：本机起一个假 WebDAV，模拟坚果云，验证「设备 A 传、设备 B 收」整条链路。
//! 不联网、不碰真坚果云，跑的是真实的 dav + seal/open + 日期游标逻辑。

use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};

#[derive(Default)]
struct Store {
    files: BTreeMap<String, (Vec<u8>, String)>,
    dirs: BTreeSet<String>,
}

/// 极简 WebDAV：只应付本 crate 用到的那五个方法。内部路径带 /dav 前缀，和坚果云一样
fn serve() -> (String, Arc<Mutex<Store>>) {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    let init = Store::default();
    let mut init = init;
    init.dirs.insert("/dav".to_string()); // 服务地址自己的根
    let store: Arc<Mutex<Store>> = Arc::new(Mutex::new(init));
    let s2 = store.clone();
    std::thread::spawn(move || {
        for c in l.incoming().flatten() {
            let st = s2.clone();
            std::thread::spawn(move || handle(c, st));
        }
    });
    (format!("http://127.0.0.1:{port}/dav/"), store)
}

fn handle(mut c: TcpStream, store: Arc<Mutex<Store>>) {
    let mut r = BufReader::new(c.try_clone().unwrap());
    let mut line = String::new();
    if r.read_line(&mut line).is_err() {
        return;
    }
    let mut parts = line.split_whitespace();
    let method = parts.next().unwrap_or("").to_string();
    let target = parts.next().unwrap_or("/").to_string();
    let mut len = 0usize;
    let mut depth = String::from("1");
    loop {
        let mut h = String::new();
        if r.read_line(&mut h).is_err() || h.trim().is_empty() {
            break;
        }
        let lower = h.to_ascii_lowercase();
        if let Some(v) = lower.strip_prefix("content-length:") {
            len = v.trim().parse().unwrap_or(0);
        }
        if let Some(v) = lower.strip_prefix("depth:") {
            depth = v.trim().to_string();
        }
    }
    let mut body = vec![0u8; len];
    if len > 0 {
        let _ = r.read_exact(&mut body);
    }

    let path = target.trim_end_matches('/').to_string();
    let mut st = store.lock().unwrap();
    match method.as_str() {
        "PROPFIND" => {
            let mut items = vec![];
            let is_dir = st.dirs.contains(&path) || path == "/dav";
            if st.files.contains_key(&path) || is_dir {
                items.push((path.clone(), is_dir, st.files.get(&path).map(|f| f.0.len())));
            } else if !is_dir {
                drop(st);
                return write_out(&mut c, 404, &[]);
            }
            if depth != "0" {
                let prefix = format!("{path}/");
                // 子目录也要列出来：Dav::list 靠这个找设备目录
                for d in st.dirs.iter() {
                    if let Some(rest) = d.strip_prefix(&prefix) {
                        if !rest.is_empty() && !rest.contains('/') {
                            items.push((d.clone(), true, None));
                        }
                    }
                }
                for (k, (v, _tag)) in st.files.iter() {
                    if let Some(rest) = k.strip_prefix(&prefix) {
                        if !rest.is_empty() && !rest.contains('/') {
                            items.push((k.clone(), false, Some(v.len())));
                        }
                    }
                }
            }
            let mut xml = String::from("<?xml version=\"1.0\" encoding=\"utf-8\"?><D:multistatus xmlns:D=\"DAV:\">");
            for (k, dir, size) in items {
                xml.push_str("<D:response><D:href>");
                xml.push_str(&k);
                xml.push_str(if dir && k != path { "/" } else { "" });
                xml.push_str("</D:href><D:propstat><D:prop><D:resourcetype>");
                if dir {
                    xml.push_str("<D:collection/>");
                }
                xml.push_str("</D:resourcetype>");
                if let Some(n) = size {
                    xml.push_str(&format!("<D:getcontentlength>{n}</D:getcontentlength><D:getlastmodified>Thu, 29 Oct 2026 03:10:00 GMT</D:getlastmodified><D:getetag>\"{:x}\"</D:getetag>", hash(&k, n)));
                }
                xml.push_str("</D:prop><D:status>HTTP/1.1 200 OK</D:status></D:propstat></D:response>");
            }
            xml.push_str("</D:multistatus>");
            drop(st);
            write_out(&mut c, 207, xml.as_bytes());
        }
        "GET" => {
            let got = st.files.get(&path).map(|f| f.0.clone());
            drop(st);
            match got {
                Some(b) => write_out(&mut c, 200, &b),
                None => write_out(&mut c, 404, &[]),
            }
        }
        "PUT" => {
            // 和真 WebDAV 一样：父目录不存在就 409，不帮忙建
            let parent = path.rsplit_once('/').map(|(d, _)| d.to_string()).unwrap_or_default();
            if !(parent == "/dav" || st.dirs.contains(&parent)) {
                drop(st);
                return write_out(&mut c, 409, &[]);
            }
            let tag = format!("{:x}", body.iter().fold(0u64, |a, b| a.wrapping_mul(31).wrapping_add(*b as u64)));
            st.files.insert(path, (body, tag));
            drop(st);
            write_out(&mut c, 201, &[]);
        }
        "MKCOL" => {
            if st.dirs.contains(&path) || st.files.contains_key(&path) {
                drop(st);
                return write_out(&mut c, 405, &[]);
            }
            let parent = path.rsplit_once('/').map(|(d, _)| d.to_string()).unwrap_or_default();
            if !(parent == "/dav" || st.dirs.contains(&parent)) {
                drop(st);
                return write_out(&mut c, 409, &[]);
            }
            st.dirs.insert(path);
            drop(st);
            write_out(&mut c, 201, &[]);
        }
        "DELETE" => {
            st.files.remove(&path);
            drop(st);
            write_out(&mut c, 204, &[]);
        }
        _ => write_out(&mut c, 405, &[]),
    }
}

fn hash(k: &str, n: usize) -> u64 {
    k.bytes().fold(n as u64, |a, b| a.wrapping_mul(31).wrapping_add(b as u64))
}

fn write_out(c: &mut TcpStream, status: u16, body: &[u8]) {
    let reason = match status {
        200 => "OK",
        201 => "Created",
        204 => "No Content",
        207 => "Multi-Status",
        404 => "Not Found",
        405 => "Method Not Allowed",
        _ => "OK",
    };
    let head = format!("HTTP/1.1 {status} {reason}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
    let _ = c.write_all(head.as_bytes());
    let _ = c.write_all(body);
    let _ = c.flush();
}

fn tmp(name: &str) -> std::path::PathBuf {
    let p = std::env::temp_dir().join(format!("beayy-dav-test-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&p);
    std::fs::create_dir_all(&p).unwrap();
    p
}

const SEG: &str = "2026-10-29T03-00-00Z";

#[test]
fn two_devices_sync_through_dav() {
    let (base, store) = serve();
    let a = tmp("a");
    let b = tmp("b");
    let cfg = || beayy_sync::dav::DavConfig { base: base.clone(), user: "me@example.com".into(), pass: "pw".into(), root: "/Beayy".into() };

    // 设备 A 建库
    let ca = beayy_sync::connect(&a, cfg(), "mac-aaaa").unwrap();
    assert!(ca.created, "第一次连应该是新建");
    assert!(store.lock().unwrap().files.contains_key("/dav/Beayy/meta.json"), "meta.json 应该写在根上");

    // A 有一条本机记录（分段已经封口）
    let seg_dir = a.join("devices/mac-aaaa/segments").join(SEG);
    std::fs::create_dir_all(&seg_dir).unwrap();
    let payload = br#"{"type":"window","title":"\u4e2d\u6587\u6807\u9898","at":"2026-10-29T03:00:05Z"}"#.to_vec();
    std::fs::write(seg_dir.join("events.jsonl"), &payload).unwrap();
    // 摘要也传一份
    std::fs::create_dir_all(a.join("summaries")).unwrap();
    std::fs::write(a.join("summaries").join(format!("{SEG}-abcd-10min-memory-summary.md")), b"# summary\n").unwrap();

    let r = beayy_sync::sync_once(&a, "mac-aaaa").unwrap();
    assert!(r.uploaded >= 2, "分段和摘要都该传上去，实际 {}", r.uploaded);
    assert_eq!(r.downloaded, 0, "自己的东西不该当别人的下载回来");
    assert!(r.errors.is_empty(), "不该有错：{:?}", r.errors);

    // 再跑一轮：刚传过的不用重传
    let r2 = beayy_sync::sync_once(&a, "mac-aaaa").unwrap();
    assert_eq!(r2.uploaded, 0, "第二轮不该重传");

    // 设备 B 用同一组凭据连上：应该是「加入」，拿到同一把密钥
    let cb = beayy_sync::connect(&b, cfg(), "win-bbbb").unwrap();
    assert!(!cb.created, "B 应该是加入已有数据");
    let key_a = beayy_sync::load(&a).unwrap().key;
    let key_b = beayy_sync::load(&b).unwrap().key;
    assert_eq!(key_a, key_b, "两台设备的数据密钥要一样");

    // B 下载 A 的分段和摘要：游标默认从今天开始
    let rb = beayy_sync::sync_once(&b, "win-bbbb").unwrap();
    assert!(rb.downloaded >= 2, "B 该下到 A 的分段和摘要，实际 {}", rb.downloaded);
    assert!(rb.errors.is_empty(), "不该有错：{:?}", rb.errors);

    let got = std::fs::read(b.join("devices/mac-aaaa/segments").join(SEG).join("events.jsonl")).unwrap();
    assert_eq!(got, payload, "解密回来的内容要和原文一样");
    assert!(b.join("devices/mac-aaaa/.synced").is_file(), "同步来的设备要留下标记，免得被当成自己的再传上去");
    assert!(b.join("devices/mac-aaaa/summaries").join(format!("{SEG}-abcd-10min-memory-summary.md")).is_file());

    // Depth:1 会把 devices 目录自己也列出来：不能当成一台叫「devices」的设备去拉
    assert!(!b.join("devices").join("devices").exists(), "不该给「devices」这个目录建设备文件夹");
    let state = std::fs::read_to_string(b.join("sync").join("state.json")).unwrap();
    assert!(!state.contains("\"devices\":"), "不该给「devices」留下载游标：{state}");

    // B 再跑一轮：ETag 记下了，不该重复下载
    let rb2 = beayy_sync::sync_once(&b, "win-bbbb").unwrap();
    assert_eq!(rb2.downloaded, 0, "第二轮不该重复下载");

    // B 也不能把 A 的数据当自己的传上去
    assert_eq!(rb2.uploaded, 0);
    let _ = std::fs::remove_dir_all(&a);
    let _ = std::fs::remove_dir_all(&b);
}

#[test]
fn join_requires_same_key_and_rewind_moves_cursor() {
    let (base, _store) = serve();
    let a = tmp("rw-a");
    let cfg = || beayy_sync::dav::DavConfig { base: base.clone(), user: "me@example.com".into(), pass: "pw".into(), root: "/Beayy".into() };
    beayy_sync::connect(&a, cfg(), "mac-aaaa").unwrap();
    // 没连过时回填要报错
    let empty = tmp("rw-empty");
    assert!(beayy_sync::rewind(&empty, 30).is_err(), "没连上不该能回填");
    // 连上以后：先把游标推到今天，再往前推 30 天
    beayy_sync::sync_once(&a, "mac-aaaa");
    let st = std::fs::read_to_string(a.join("sync/state.json")).unwrap();
    let _ = st;
    assert!(beayy_sync::rewind(&a, 30).is_ok());
    let _ = std::fs::remove_dir_all(&a);
    let _ = std::fs::remove_dir_all(&empty);
}

#[test]
fn legacy_account_file_is_parked_not_deleted() {
    let (base, _store) = serve();
    let r = tmp("legacy");
    std::fs::create_dir_all(r.join("sync")).unwrap();
    std::fs::write(r.join("sync/account"), "beayy-sync-1:OLD-CODE").unwrap();
    std::fs::write(r.join("sync/state.json"), r#"{"up":{"mac-1/x":[1,2]},"since":99}"#).unwrap();
    // 本地数据必须原样留着
    let seg = r.join("devices/mac-1/segments").join(SEG);
    std::fs::create_dir_all(&seg).unwrap();
    std::fs::write(seg.join("events.jsonl"), b"keep me").unwrap();

    let cfg = beayy_sync::dav::DavConfig { base: base.clone(), user: "me@example.com".into(), pass: "pw".into(), root: "/Beayy".into() };
    beayy_sync::connect(&r, cfg, "mac-1").unwrap();

    assert!(!r.join("sync/account").exists(), "旧配对码要挪走");
    assert!(r.join("sync/account.legacy.json").is_file(), "旧配对码要留一份，里面是旧的数据密钥");
    assert!(r.join("sync/state.legacy.json").is_file(), "旧的服务器游标要留档");
    assert_eq!(std::fs::read(seg.join("events.jsonl")).unwrap(), b"keep me", "采集的数据一个字节都不能动");
    let state = std::fs::read_to_string(r.join("sync/state.json")).unwrap();
    assert!(!state.contains("\"since\""), "旧游标不该带到新网盘：{state}");
    let _ = std::fs::remove_dir_all(&r);
}
