//! WebDAV 存取层：坚果云（https://dav.jianguoyun.com/dav/）以及任何标准 WebDAV 服务。
//!
//! 只实现同步用得到的五个方法：PROPFIND / GET / PUT / MKCOL / DELETE。
//! 每条请求都过一遍限速器：串行、最小间隔、30 分钟滑动窗口；坚果云超限返回
//! 503 Too many requests (ExceptionBlockedTemporarily)，实测封约 6 小时，所以退避是小时级的。
//!
//! 路径一律用「相对同步根」的形式，不带前导斜杠，例如
//! devices/mac-1a2b3c4d/segments/2026/10/29/2026-10-29T03-00-00Z.enc

use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine;
use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// 单条请求的总超时（PUT 传几十 KB，60 秒足够；慢到这样基本是网络断了）
const TIMEOUT: Duration = Duration::from_secs(60);
/// PROPFIND 只要这几个属性，不要 allprop（坚果云对 allprop 会回一大堆没用的）
const PROPFIND_BODY: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<d:propfind xmlns:d="DAV:"><d:prop>
<d:resourcetype/><d:getcontentlength/><d:getlastmodified/><d:getetag/>
</d:prop></d:propfind>"#;

#[derive(Clone, Debug)]
pub struct DavConfig {
    /// 服务地址，例如 https://dav.jianguoyun.com/dav/（结尾斜杠可有可无）
    pub base: String,
    /// 坚果云账号邮箱
    pub user: String,
    /// 第三方应用密码（不是登录密码）
    pub pass: String,
    /// 同步根，例如 /Beayy
    pub root: String,
}

impl DavConfig {
    pub fn jianguoyun(user: impl Into<String>, pass: impl Into<String>) -> Self {
        DavConfig {
            base: "https://dav.jianguoyun.com/dav/".into(),
            user: user.into(),
            pass: pass.into(),
            root: "/Beayy".into(),
        }
    }

    /// 规范化：base 去掉结尾斜杠，root 保证前后各一个斜杠、结尾不带
    fn normalized(&self) -> (String, String) {
        let base = self.base.trim().trim_end_matches('/').to_string();
        let root = format!("/{}", self.root.trim().trim_matches('/'));
        let root = if root == "/" { String::new() } else { root };
        (base, root)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Entry {
    /// 相对同步根的路径（已百分号解码，不带前导斜杠）
    pub path: String,
    pub is_dir: bool,
    pub len: Option<u64>,
    pub modified: Option<i64>,
    pub etag: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum DavError {
    /// 401/403：地址、账号或应用密码不对
    Auth,
    /// 503/429 Too many requests：被坚果云限流了
    Throttled,
    NotFound,
    Status(u16, String),
    Transport(String),
    Parse(String),
}

impl std::fmt::Display for DavError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DavError::Auth => write!(f, "账号或应用密码不对（应用密码不是登录密码）"),
            DavError::Throttled => write!(f, "被坚果云限流了，等一会儿再同步"),
            DavError::NotFound => write!(f, "网盘上没有这个文件"),
            DavError::Status(c, m) => write!(f, "服务器返回 {c}{m}"),
            DavError::Transport(e) => write!(f, "连不上：{e}"),
            DavError::Parse(e) => write!(f, "看不懂服务器的回应：{e}"),
        }
    }
}

impl std::error::Error for DavError {}

/// 限速器：串行 + 最小间隔 + 滑动窗口，另带一个「被封到什么时候」
#[derive(Debug)]
pub struct RateLimit {
    min_gap: Duration,
    window: Duration,
    max_in_window: usize,
    hits: VecDeque<Instant>,
    blocked_until: Option<Instant>,
}

impl RateLimit {
    pub fn new(min_gap: Duration, window: Duration, max_in_window: usize) -> Self {
        RateLimit { min_gap, window, max_in_window, hits: VecDeque::new(), blocked_until: None }
    }

    /// 坚果云免费版：600 次/30 分钟。我们只用到 400，留三分之一余量
    pub fn conservative() -> Self {
        RateLimit::new(Duration::from_millis(250), Duration::from_secs(1800), 400)
    }

    /// 被限流后要等到什么时候（None＝没被封）
    pub fn blocked_for(&self, now: Instant) -> Option<Duration> {
        self.blocked_until.and_then(|t| t.checked_duration_since(now)).filter(|d| !d.is_zero())
    }

    /// 记一次被限流
    pub fn block(&mut self, backoff: Duration, now: Instant) {
        self.blocked_until = Some(now + backoff);
    }

    /// 纯计算：要等多久才能发下一条请求（不发请求、不睡觉，方便单测）
    pub fn wait_for(&mut self, now: Instant) -> Duration {
        if let Some(d) = self.blocked_for(now) {
            return d;
        }
        while let Some(t) = self.hits.front() {
            if now.duration_since(*t) >= self.window {
                self.hits.pop_front();
            } else {
                break;
            }
        }
        let mut wait = Duration::ZERO;
        if let Some(last) = self.hits.back() {
            let since = now.duration_since(*last);
            if since < self.min_gap {
                wait = self.min_gap - since;
            }
        }
        if self.hits.len() >= self.max_in_window {
            if let Some(oldest) = self.hits.front() {
                let until = *oldest + self.window;
                if until > now {
                    wait = wait.max(until.duration_since(now));
                }
            }
        }
        wait
    }

    /// 真发请求前调用：该等就睡，然后记一次
    pub fn acquire(&mut self) {
        let now = Instant::now();
        let w = self.wait_for(now);
        if !w.is_zero() {
            std::thread::sleep(w);
        }
        self.hits.push_back(Instant::now());
        let now = Instant::now();
        while let Some(t) = self.hits.front() {
            if now.duration_since(*t) >= self.window {
                self.hits.pop_front();
            } else {
                break;
            }
        }
    }
}

pub struct Dav {
    cfg: DavConfig,
    agent: ureq::Agent,
    limit: RateLimit,
    /// 连续被限流的次数，用来算指数退避
    throttled_streak: u32,
    /// 这一轮里已经确认存在的目录。上传时每块都 mkcol_all 一次会在坚果云上白烧两三倍额度
    made_dirs: std::collections::BTreeSet<String>,
}

impl Dav {
    pub fn new(cfg: DavConfig) -> Self {
        let agent = ureq::Agent::config_builder()
            .proxy(None)
            // 证书策略统一在 beayy_core::tls()（电脑走系统证书库，Android 走 rustls）
            .tls_config(beayy_core::tls())
            .timeout_global(Some(TIMEOUT))
            // WebDAV 用的 PROPFIND / MKCOL 不是 HTTP 标准方法，ureq 默认会拒发
            .allow_non_standard_methods(true)
            .http_status_as_error(false)
            .build()
            .into();
        Dav { cfg, agent, limit: RateLimit::conservative(), throttled_streak: 0, made_dirs: Default::default() }
    }

    pub fn limit(&mut self) -> &mut RateLimit {
        &mut self.limit
    }

    pub fn blocked_for(&self) -> Option<Duration> {
        self.limit.blocked_for(Instant::now())
    }

    fn auth(&self) -> String {
        format!("Basic {}", B64.encode(format!("{}:{}", self.cfg.user, self.cfg.pass)))
    }

    /// 相对路径 → 完整 URL
    fn url(&self, path: &str) -> String {
        let (base, root) = self.cfg.normalized();
        let path = path.trim_matches('/');
        if path.is_empty() {
            format!("{base}{root}/")
        } else {
            format!("{base}{root}/{}", encode_path(path))
        }
    }

    /// 同步根本身的 URL
    pub fn root_url(&self) -> String {
        self.url("")
    }

    /// 服务地址里的路径前缀：https://dav.jianguoyun.com/dav/ → /dav
    fn base_path(&self) -> String {
        let base = self.cfg.base.trim().trim_end_matches('/');
        match base.find("://") {
            Some(i) => {
                let after = &base[i + 3..];
                match after.find('/') {
                    Some(j) => after[j..].to_string(),
                    None => String::new(),
                }
            }
            None => base.to_string(),
        }
    }

    /// 把服务端的 href 换算成相对同步根的路径；不在同步根底下就返回 None
    pub fn relative(&self, href: &str) -> Option<String> {
        let (_, root) = self.cfg.normalized();
        let path = decode_path(href_path(href).trim_end_matches('/'));
        let base = self.base_path();
        let path = if base.is_empty() { path.as_str() } else { path.strip_prefix(&base).unwrap_or(&path) };
        let root = decode_path(&root);
        let rest = path.strip_prefix(&root)?;
        let rest = rest.trim_matches('/');
        (!rest.is_empty()).then(|| rest.to_string())
    }

    /// 发一条请求，返回 (状态码, 响应体)。限流和网络错误都归一成 DavError
    fn send(&mut self, method: &str, path: &str, body: Option<&[u8]>, depth: Option<&str>) -> Result<(u16, Vec<u8>), DavError> {
        self.limit.acquire();
        let url = self.url(path);
        let mut req = ureq::http::Request::builder()
            .method(method)
            .uri(&url)
            .header("authorization", self.auth());
        if let Some(d) = depth {
            req = req.header("depth", d);
        }
        let request = match body {
            Some(b) => req.header("content-type", "application/octet-stream").body(b.to_vec()),
            None => req.header("content-type", "application/xml; charset=utf-8").body(Vec::new()),
        }
        .map_err(|e| DavError::Transport(format!("请求构造失败：{e}")))?;

        let mut resp = match self.agent.run(request) {
            Ok(r) => r,
            Err(e) => return Err(DavError::Transport(e.to_string())),
        };
        let status = resp.status().as_u16();
        let bytes = resp.body_mut().read_to_vec().map_err(|e| DavError::Transport(e.to_string()))?;

        if status == 503 || status == 429 {
            self.throttled_streak = (self.throttled_streak + 1).min(5);
            let backoff = Duration::from_secs(300 * 2u64.pow(self.throttled_streak - 1));
            self.limit.block(backoff, Instant::now());
            return Err(DavError::Throttled);
        }
        self.throttled_streak = 0;
        if status == 401 || status == 403 {
            return Err(DavError::Auth);
        }
        Ok((status, bytes))
    }

    /// 列一个目录（Depth: 1）。不存在的目录返回空列表
    pub fn list(&mut self, path: &str) -> Result<Vec<Entry>, DavError> {
        let (status, body) = self.send("PROPFIND", path, Some(PROPFIND_BODY.as_bytes()), Some("1"))?;
        if status == 404 {
            return Ok(Vec::new());
        }
        if !(200..300).contains(&status) {
            return Err(DavError::Status(status, String::from_utf8_lossy(&body).trim().to_string()));
        }
        let xml = String::from_utf8_lossy(&body);
        let mut out = Vec::new();
        for e in parse_propfind(&xml)? {
            if let Some(rel) = self.relative(&e.href) {
                out.push(Entry { path: rel, is_dir: e.is_dir, len: e.len, modified: e.modified, etag: e.etag });
            }
        }
        Ok(out)
    }

    /// 读一个文件。404 返回 Ok(None)
    pub fn get(&mut self, path: &str) -> Result<Option<Vec<u8>>, DavError> {
        let (status, body) = self.send("GET", path, None, None)?;
        match status {
            200..=299 => Ok(Some(body)),
            404 | 410 => Ok(None),
            _ => Err(DavError::Status(status, String::from_utf8_lossy(&body).trim().to_string())),
        }
    }

    /// 写一个文件（覆盖）
    pub fn put(&mut self, path: &str, bytes: &[u8]) -> Result<(), DavError> {
        let (status, body) = self.send("PUT", path, Some(bytes), None)?;
        if (200..300).contains(&status) {
            Ok(())
        } else {
            Err(DavError::Status(status, String::from_utf8_lossy(&body).trim().to_string()))
        }
    }

    /// 建目录。已存在（405/301/302）算成功
    pub fn mkcol(&mut self, path: &str) -> Result<(), DavError> {
        let (status, body) = self.send("MKCOL", path, None, None)?;
        match status {
            200..=299 | 405 | 301 | 302 => Ok(()),
            _ => Err(DavError::Status(status, String::from_utf8_lossy(&body).trim().to_string())),
        }
    }

    /// 逐级建目录：a/b/c 会依次 mkcol a、a/b、a/b/c。
    /// 同一轮里建过的目录记下来，后面的块直接跳过——坚果云 600 次/30 分钟，
    /// 每块都 mkcol_all 的话一轮上传能白烧两三倍额度。
    pub fn mkcol_all(&mut self, path: &str) -> Result<(), DavError> {
        let mut acc = String::new();
        for seg in path.trim_matches('/').split('/').filter(|s| !s.is_empty()) {
            if !acc.is_empty() {
                acc.push('/');
            }
            acc.push_str(seg);
            if self.made_dirs.contains(&acc) {
                continue;
            }
            self.mkcol(&acc)?;
            self.made_dirs.insert(acc.clone());
        }
        Ok(())
    }

    /// 删一个文件或目录。不存在也算成功（幂等）
    pub fn delete(&mut self, path: &str) -> Result<(), DavError> {
        let (status, body) = self.send("DELETE", path, None, None)?;
        match status {
            200..=299 | 404 | 410 => Ok(()),
            _ => Err(DavError::Status(status, String::from_utf8_lossy(&body).trim().to_string())),
        }
    }

    /// 用一次 PROPFIND 验证地址、账号、应用密码对不对
    pub fn check(&mut self) -> Result<(), DavError> {
        let (status, body) = self.send("PROPFIND", "", Some(PROPFIND_BODY.as_bytes()), Some("0"))?;
        match status {
            200..=299 | 404 => Ok(()),
            _ => Err(DavError::Status(status, String::from_utf8_lossy(&body).trim().to_string())),
        }
    }
}

// ---------- href 与 XML ----------

/// 从 href（可能是绝对 URL，也可能是绝对路径）里取出路径部分
fn href_path(href: &str) -> &str {
    let h = href.trim();
    let rest = match h.find("://") {
        Some(i) => {
            let after = &h[i + 3..];
            match after.find('/') {
                Some(j) => &after[j..],
                None => "/",
            }
        }
        None => h,
    };
    rest.split(['?', '#']).next().unwrap_or(rest)
}

fn decode_path(p: &str) -> String {
    let b = p.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let (Some(h), Some(l)) = (hex(b[i + 1]), hex(b[i + 2])) {
                out.push(h * 16 + l);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex(c: u8) -> Option<u8> {
    match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        b'A'..=b'F' => Some(c - b'A' + 10),
        _ => None,
    }
}

/// 编码路径：只转义会破坏 URL 的字符，斜杠保留
fn encode_path(p: &str) -> String {
    let mut out = String::with_capacity(p.len());
    for &b in p.as_bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' | b'/' => out.push(b as char),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

#[derive(Debug, Default)]
struct RawEntry {
    href: String,
    is_dir: bool,
    len: Option<u64>,
    modified: Option<i64>,
    etag: Option<String>,
}

/// 解析 PROPFIND 的 multistatus。命名空间前缀不固定，一律按「去前缀的本地名」匹配
fn parse_propfind(xml: &str) -> Result<Vec<RawEntry>, DavError> {
    use quick_xml::events::Event;
    use quick_xml::Reader;

    let mut r = Reader::from_str(xml);
    r.config_mut().trim_text(true);
    let mut out: Vec<RawEntry> = Vec::new();
    let mut cur: Option<RawEntry> = None;
    let mut in_prop = false;
    let mut text = String::new();
    let mut leaf = String::new();
    let mut in_collection = false;

    loop {
        match r.read_event() {
            Ok(Event::Start(e)) => {
                let name = local_name(e.name().as_ref());
                match name.as_str() {
                    "response" => cur = Some(RawEntry::default()),
                    "prop" => in_prop = true,
                    "collection" => in_collection = true,
                    "href" => {
                        leaf = name;
                        text.clear();
                    }
                    "getcontentlength" | "getlastmodified" | "getetag" if in_prop => {
                        leaf = name;
                        text.clear();
                    }
                    _ => {}
                }
            }
            Ok(Event::Empty(e)) => {
                let name = local_name(e.name().as_ref());
                if name == "collection" {
                    in_collection = true;
                }
            }
            Ok(Event::Text(t)) => {
                if !leaf.is_empty() {
                    text.push_str(&t.xml_content(quick_xml::XmlVersion::Implicit1_0));
                }
            }
            Ok(Event::End(e)) => {
                let name = local_name(e.name().as_ref());
                match name.as_str() {
                    "response" => {
                        if let Some(c) = cur.take() {
                            out.push(c);
                        }
                    }
                    "prop" => in_prop = false,
                    "collection" => {}
                    "href" => {
                        if let Some(c) = cur.as_mut() {
                            let v = text.trim().to_string();
                            if c.href.is_empty() {
                                c.href = v;
                            }
                        }
                        leaf.clear();
                    }
                    "getcontentlength" => {
                        if let Some(c) = cur.as_mut() {
                            c.len = text.trim().parse().ok();
                        }
                        leaf.clear();
                    }
                    "getlastmodified" => {
                        if let Some(c) = cur.as_mut() {
                            c.modified = parse_http_date(text.trim());
                        }
                        leaf.clear();
                    }
                    "getetag" => {
                        if let Some(c) = cur.as_mut() {
                            let v = text.trim().trim_matches('"').to_string();
                            if !v.is_empty() {
                                c.etag = Some(v);
                            }
                        }
                        leaf.clear();
                    }
                    "resourcetype" => {
                        if let Some(c) = cur.as_mut() {
                            c.is_dir = in_collection;
                        }
                        in_collection = false;
                    }
                    _ => {}
                }
            }
            Ok(Event::Eof) => break,
            Err(e) => return Err(DavError::Parse(format!("第 {} 个字节：{e}", r.buffer_position()))),
            _ => {}
        }
    }
    Ok(out)
}

fn local_name(q: &str) -> String {
    q.rsplit(':').next().unwrap_or("").to_string()
}

/// Wed, 21 Oct 2015 07:28:00 GMT → unix 秒。解析不了就算了，只是用来判断新旧。
/// 不用 parse_from_rfc2822：它会校验星期几和日期对不对得上，服务器写成什么样都可能被拒。
fn parse_http_date(s: &str) -> Option<i64> {
    let s = s.trim();
    // "Wed, 29 Oct 2026 03:10:00 GMT" → 砍掉星期几再解析：留着它会因为「星期几和日期对不上」被拒
    let rest = match s.find(',') {
        Some(i) => s[i + 1..].trim(),
        None => s,
    };
    for f in ["%d %b %Y %H:%M:%S GMT", "%d %b %Y %H:%M:%S"] {
        if let Ok(d) = chrono::NaiveDateTime::parse_from_str(rest, f) {
            return Some(d.and_utc().timestamp());
        }
    }
    chrono::DateTime::parse_from_rfc3339(s).ok().map(|d| d.timestamp())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relative_paths() {
        let d = Dav::new(DavConfig::jianguoyun("a@b.com", "x"));
        assert_eq!(
            d.relative("https://dav.jianguoyun.com/dav/Beayy/devices/mac-1/segments/2026/10/29/a.enc").as_deref(),
            Some("devices/mac-1/segments/2026/10/29/a.enc")
        );
        assert_eq!(d.relative("/dav/Beayy/devices/mac-1/").as_deref(), Some("devices/mac-1"));
        assert_eq!(d.relative("/dav/Beayy/"), None);
        assert_eq!(d.relative("/dav/Other/x"), None);
        assert_eq!(d.relative("/dav/Beayy/devices/win%2D1/x.enc").as_deref(), Some("devices/win-1/x.enc"));
    }

    #[test]
    fn parse_multistatus() {
        let xml = r#"<?xml version="1.0" encoding="utf-8"?>
<D:multistatus xmlns:D="DAV:">
  <D:response>
    <D:href>/dav/Beayy/devices/</D:href>
    <D:propstat><D:prop><D:resourcetype><D:collection/></D:resourcetype></D:prop><D:status>HTTP/1.1 200 OK</D:status></D:propstat>
  </D:response>
  <D:response>
    <D:href>/dav/Beayy/devices/mac-1/segments/2026/10/29/x.enc</D:href>
    <D:propstat><D:prop>
      <D:resourcetype/>
      <D:getcontentlength>1234</D:getcontentlength>
      <D:getlastmodified>Wed, 29 Oct 2026 03:10:00 GMT</D:getlastmodified>
      <D:getetag>"abc123"</D:getetag>
    </D:prop><D:status>HTTP/1.1 200 OK</D:status></D:propstat>
  </D:response>
</D:multistatus>"#;
        let e = parse_propfind(xml).unwrap();
        assert_eq!(e.len(), 2);
        assert!(e[0].is_dir);
        assert_eq!(e[1].len, Some(1234));
        assert_eq!(e[1].etag.as_deref(), Some("abc123"));
        assert!(e[1].modified.unwrap() > 1_700_000_000);
    }

    #[test]
    fn rate_limit_window() {
        let mut rl = RateLimit::new(Duration::from_millis(100), Duration::from_secs(10), 2);
        let t0 = Instant::now();
        assert_eq!(rl.wait_for(t0), Duration::ZERO);
        rl.hits.push_back(t0);
        assert_eq!(rl.wait_for(t0), Duration::from_millis(100));
        rl.hits.push_back(t0 + Duration::from_millis(100));
        assert_eq!(rl.wait_for(t0 + Duration::from_millis(200)), Duration::from_millis(9800));
    }

    #[test]
    fn blocked_after_throttle() {
        let mut rl = RateLimit::conservative();
        let t0 = Instant::now();
        rl.block(Duration::from_secs(600), t0);
        assert_eq!(rl.wait_for(t0), Duration::from_secs(600));
        assert_eq!(rl.blocked_for(t0 + Duration::from_secs(599)), Some(Duration::from_secs(1)));
        assert_eq!(rl.blocked_for(t0 + Duration::from_secs(601)), None);
    }
}
