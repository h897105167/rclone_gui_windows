//! 假的 K-Vault 站点：用户真实站点会应答的那个 HTTP 面。
//!
//! 跑在 `127.0.0.1` 的临时端口上，用一个普通 OS 线程接连接——测试本身是异步的，
//! 但这里不需要运行时，写一个阻塞的 accept 循环比在测试里塞个 HTTP 服务器好懂。
//!
//! 它只回答插件解析器认的那几种形状（见插件仓库的 `api.rs`），并且把收到的上传
//! 整份记下来：宿主发出去的 multipart 长什么样、字段是不是排在文件前面、
//! `Idempotency-Key` 前缀对不对，这几件事只有在这里看得见。
//!
//! 上传会被真的收进这份内存里的「站点文件表」，之后列目录读的就是同一张表。
//! 这样用例能问出「文件到底落在哪一层」——只核请求字段的话，插件把目录写错、
//! 站点把文件放到别处，两种错都看不出来。

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use serde_json::{json, Value};

/// 站点里存着的一份文件。列目录和上传读写的都是这一个结构。
#[derive(Clone, Debug)]
pub struct Stored {
    pub id: String,
    pub name: String,
    /// 站点自己的目录写法，不带首尾斜杠；空串是根。
    pub folder: String,
    pub size: u64,
    pub uploaded_at: String,
}

/// 站点一开局就声称自己存着的文件。分两页给，第二页要跟着游标才会走到。
fn seed() -> Vec<Stored> {
    vec![
        Stored {
            id: "f1".into(),
            name: "photo.png".into(),
            folder: "album".into(),
            size: 10,
            uploaded_at: "2026-01-02T03:04:05Z".into(),
        },
        Stored {
            id: "f2".into(),
            name: "big.bin".into(),
            folder: "album/2026".into(),
            size: 2048,
            uploaded_at: "2026-02-03T04:05:06Z".into(),
        },
        Stored {
            id: "f3".into(),
            name: "notes.txt".into(),
            folder: "album".into(),
            size: 5,
            uploaded_at: "2026-03-04T05:06:07Z".into(),
        },
    ]
}

/// 一次上传的收件记录：测试要核字节、核字段顺序、核幂等键。
#[derive(Clone, Debug, Default)]
pub struct Received {
    pub path: String,
    pub idempotency_key: String,
    pub content_type: String,
    /// 表单字段，按到达顺序；文件段不算在内。
    pub fields: Vec<(String, String)>,
    pub file_field: String,
    pub file_name: String,
    pub file_bytes: Vec<u8>,
    /// 第一个表单字段在 multipart 正文里的偏移，以及文件段的偏移。
    /// 前者更小，就说明字段排在了文件前面。
    pub field_offset: usize,
    pub file_offset: usize,
}

impl Received {
    /// 所有文本字段都排在文件之前。宿主答应这么做，是为了让服务端在收字节
    /// 之前就知道该往哪儿存。
    pub fn fields_before_file(&self) -> bool {
        self.field_offset < self.file_offset
    }
}

/// 站点判断「这是不是同一个文件」时看多远。
///
/// 真实站点怎么算，插件这边看不出来；两种读法都说得通，所以让用例自己挑一种，
/// 而不是替站点认定一个。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Dedupe {
    /// 同一个目录里同名同大小才算同一份。
    SameFolder,
    /// 全站范围：别的目录里同名同大小也算同一份，于是新目录里什么都不多出来。
    WholeSite,
}

pub struct MockSite {
    addr: SocketAddr,
    received: Arc<Mutex<Vec<Received>>>,
    deleted: Arc<Mutex<Vec<Delete>>>,
    hits: Arc<Mutex<Vec<String>>>,
    files: Arc<Mutex<Vec<Stored>>>,
    dedupe: Arc<Mutex<Dedupe>>,
    _thread: JoinHandle<()>,
}

impl MockSite {
    pub fn start() -> MockSite {
        let listener = TcpListener::bind("127.0.0.1:0").expect("绑定本机端口失败");
        let addr = listener.local_addr().expect("取端口失败");
        let received: Arc<Mutex<Vec<Received>>> = Arc::new(Mutex::new(Vec::new()));
        let deleted: Arc<Mutex<Vec<Delete>>> = Arc::new(Mutex::new(Vec::new()));
        let hits: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let files: Arc<Mutex<Vec<Stored>>> = Arc::new(Mutex::new(seed()));
        let dedupe: Arc<Mutex<Dedupe>> = Arc::new(Mutex::new(Dedupe::SameFolder));
        let state = State {
            received: received.clone(),
            deleted: deleted.clone(),
            hits: hits.clone(),
            files: files.clone(),
            dedupe: dedupe.clone(),
        };
        let thread = std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { continue };
                let state = state.clone();
                std::thread::spawn(move || {
                    let _ = serve(stream, &state);
                });
            }
        });
        MockSite {
            addr,
            received,
            deleted,
            hits,
            files,
            dedupe,
            _thread: thread,
        }
    }

    /// K-Vault 远程指向的那个只读 DAV 地址。
    pub fn dav_url(&self) -> String {
        format!("http://{}/dav", self.addr)
    }

    /// 站点根，插件就是从 DAV 地址上退到这一层的。
    pub fn base(&self) -> String {
        format!("http://{}", self.addr)
    }

    pub fn uploads(&self) -> Vec<Received> {
        self.received.lock().unwrap().clone()
    }

    pub fn deleted_ids(&self) -> Vec<String> {
        self.deleted
            .lock()
            .unwrap()
            .iter()
            .map(|d| d.id.clone())
            .collect()
    }

    /// 收到的每一条请求行，形如 `METHOD path`。
    pub fn hits(&self) -> Vec<String> {
        self.hits.lock().unwrap().clone()
    }

    /// 站点现在这一层存着哪些文件（按加入顺序）。用它核对上传到底落在哪一层。
    pub fn files_in(&self, folder: &str) -> Vec<String> {
        let folder = folder.trim_matches('/');
        self.files
            .lock()
            .unwrap()
            .iter()
            .filter(|f| f.folder == folder)
            .map(|f| f.name.clone())
            .collect()
    }

    /// 站点里这份文件的完整记录，找不到就是 `None`。
    pub fn find(&self, name: &str) -> Option<Stored> {
        self.files
            .lock()
            .unwrap()
            .iter()
            .find(|f| f.name == name)
            .cloned()
    }

    /// 让站点按全站范围去重：别的目录有同名同大小的文件时，新目录里不会多出一份。
    pub fn dedupe_across_folders(&self) {
        *self.dedupe.lock().unwrap() = Dedupe::WholeSite;
    }
}

/// 站点被要求删除的东西。
#[derive(Clone, Debug)]
struct Delete {
    id: String,
}

#[derive(Clone)]
struct State {
    received: Arc<Mutex<Vec<Received>>>,
    deleted: Arc<Mutex<Vec<Delete>>>,
    hits: Arc<Mutex<Vec<String>>>,
    files: Arc<Mutex<Vec<Stored>>>,
    dedupe: Arc<Mutex<Dedupe>>,
}

fn serve(mut stream: TcpStream, state: &State) -> std::io::Result<()> {
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut request_line = String::new();
    if reader.read_line(&mut request_line)? == 0 {
        return Ok(());
    }
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("").to_string();
    let path = parts.next().unwrap_or("").to_string();

    let mut headers: BTreeMap<String, String> = BTreeMap::new();
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line)? == 0 {
            break;
        }
        let line = line.trim_end_matches(['\r', '\n']);
        if line.is_empty() {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }

    let len: usize = headers
        .get("content-length")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    let mut body = vec![0u8; len];
    if len > 0 {
        reader.read_exact(&mut body)?;
    }

    state.hits.lock().unwrap().push(format!("{method} {path}"));

    let (status, payload) = route(&method, &path, &headers, &body, state);
    let text = payload.to_string();
    write!(
        stream,
        "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        text.len(),
        text
    )?;
    stream.flush()
}

fn route(
    method: &str,
    path: &str,
    headers: &BTreeMap<String, String>,
    body: &[u8],
    state: &State,
) -> (u16, Value) {
    let without_query = path.split('?').next().unwrap_or("");
    let query = path.split_once('?').map(|(_, q)| q).unwrap_or("");

    if method == "GET" && without_query == "/api/v1/files" {
        // 每页两个：只有跟着游标再问一次的调用方才会看到剩下的，这个循环值得测。
        const PAGE: usize = 2;
        let page: usize = query
            .split('&')
            .find_map(|kv| kv.strip_prefix("cursor=page-"))
            .and_then(|n| n.parse().ok())
            .unwrap_or(1);
        let store = state.files.lock().unwrap();
        let start = (page.saturating_sub(1)) * PAGE;
        let end = (start + PAGE).min(store.len());
        let page_files: Vec<Value> = store
            .get(start..end)
            .unwrap_or(&[])
            .iter()
            .map(list_body)
            .collect();
        let complete = end >= store.len();
        let pagination = if complete {
            json!({ "listComplete": true })
        } else {
            json!({ "listComplete": false, "cursor": format!("page-{}", page + 1) })
        };
        return (
            200,
            json!({ "files": page_files, "pagination": pagination }),
        );
    }

    // 站点删一个文件走的是单数路径 `DELETE /api/v1/file/<id>`（旧版本体实现也是这么发的），
    // 复数 `/api/v1/files/<id>` 在真站点上不存在。这里只认真实形状：万一哪天调用方改成复数，
    // 会掉到下面的 404 让用例当场红，而不是被宽容匹配收下、看着像删成功了。
    if method == "DELETE" && without_query.starts_with("/api/v1/file/") {
        let id = without_query
            .trim_start_matches("/api/v1/file/")
            .to_string();
        state
            .deleted
            .lock()
            .unwrap()
            .push(Delete { id: id.clone() });
        // 删了就真的没了：后面的列目录读同一张表，用例才问得出「删完还剩什么」。
        state.files.lock().unwrap().retain(|f| f.id != id);
        return (200, json!({ "ok": true }));
    }

    if method == "POST" && without_query == "/api/v1/upload" {
        let ctype = headers.get("content-type").cloned().unwrap_or_default();
        let mut item = parse_multipart(&ctype, body);
        item.path = path.to_string();
        item.content_type = ctype;
        item.idempotency_key = headers.get("idempotency-key").cloned().unwrap_or_default();
        let folder = field(&item.fields, "folderPath")
            .trim_matches('/')
            .to_string();
        let wants_dedupe = field(&item.fields, "deduplicate") == "true";
        let size = item.file_bytes.len() as u64;
        state.received.lock().unwrap().push(item.clone());

        let mut store = state.files.lock().unwrap();
        let scope = *state.dedupe.lock().unwrap();
        let existing = if wants_dedupe {
            store.iter().position(|f| {
                f.name == item.file_name
                    && f.size == size
                    && (scope == Dedupe::WholeSite || f.folder == folder)
            })
        } else {
            None
        };
        if let Some(at) = existing {
            // 去重命中：站点答的是已经存在的那一份，可能根本不在这次请求的目录里。
            return (
                200,
                json!({
                    "file": {
                        "id": store[at].id,
                        "name": store[at].name,
                        "folderPath": dav_folder(&store[at].folder),
                    },
                    "links": { "download": format!("/f/{}", store[at].name) },
                    "deduplicated": true,
                }),
            );
        }
        let stored = Stored {
            id: format!("up-{}", store.len() + 1),
            name: item.file_name.clone(),
            folder: folder.clone(),
            size,
            uploaded_at: "2026-04-05T06:07:08Z".into(),
        };
        store.push(stored.clone());
        return (
            200,
            json!({
                "file": {
                    "id": stored.id,
                    "name": stored.name,
                    "folderPath": dav_folder(&stored.folder),
                },
                "links": { "download": format!("/f/{}", stored.name) },
                "deduplicated": false,
            }),
        );
    }

    if method == "GET" && without_query.starts_with("/dav") {
        // DAV 这一面故意是「能连上但没用」：这个计数一旦上涨，就说明有什么东西
        // 拿 WebDAV 去读了插件托管的远程。
        return (200, json!({ "dav": "read-only stub" }));
    }

    (404, json!({ "message": "not found" }))
}

/// 列表里的一份文件。目录按站点的写法带首尾斜杠。
fn list_body(f: &Stored) -> Value {
    json!({
        "id": f.id,
        "name": f.name,
        "folderPath": dav_folder(&f.folder),
        "size": f.size,
        "uploadedAt": f.uploaded_at,
    })
}

/// 站点表示目录的方式：`/album/`，根是 `/`。
fn dav_folder(folder: &str) -> String {
    if folder.is_empty() {
        "/".to_string()
    } else {
        format!("/{folder}/")
    }
}

/// 表单字段的值；没有这个字段就是空串。
fn field<'a>(fields: &'a [(String, String)], name: &str) -> &'a str {
    fields
        .iter()
        .find(|(k, _)| k == name)
        .map(|(_, v)| v.as_str())
        .unwrap_or("")
}

/// 最小 multipart 读取：够用来取回字段顺序、文件段和它的字节，不是通用解析器。
fn parse_multipart(content_type: &str, body: &[u8]) -> Received {
    let mut out = Received::default();
    let boundary = content_type
        .split(';')
        .find_map(|p| p.trim().strip_prefix("boundary="))
        .unwrap_or("")
        .trim_matches('"')
        .to_string();
    if boundary.is_empty() {
        return out;
    }
    let sep = format!("--{boundary}");
    let sep_bytes = sep.as_bytes();
    let mut offsets = Vec::new();
    let mut i = 0;
    while i + sep_bytes.len() <= body.len() {
        if &body[i..i + sep_bytes.len()] == sep_bytes {
            offsets.push(i);
            i += sep_bytes.len();
        } else {
            i += 1;
        }
    }
    for (n, start) in offsets.iter().enumerate() {
        let head_start = start + sep_bytes.len();
        let end = offsets.get(n + 1).copied().unwrap_or(body.len());
        if head_start >= end {
            continue;
        }
        let chunk = &body[head_start..end];
        let Some(split) = find_subslice(chunk, b"\r\n\r\n") else {
            continue;
        };
        let head = String::from_utf8_lossy(&chunk[..split]).to_string();
        let value_start = head_start + split + 4;
        let value_end = end.saturating_sub(2); // 下一段边界前的那个 CRLF
        let value = if value_start <= value_end {
            &body[value_start..value_end]
        } else {
            &[][..]
        };
        // 段头里 `name` 与文件段的 `filename` 都在 Content-Disposition 上；
        // 有 filename 就算文件段，其余按文本字段收。
        let name = attr(&head, "name").unwrap_or_default();
        let filename = attr(&head, "filename").unwrap_or_default();
        if !filename.is_empty() {
            out.file_field = name;
            out.file_name = filename;
            out.file_bytes = value.to_vec();
            out.file_offset = value_start;
        } else {
            if out.field_offset == 0 {
                out.field_offset = value_start;
            }
            out.fields
                .push((name, String::from_utf8_lossy(value).to_string()));
        }
    }
    out
}

/// 段头里 `key="..."` 的值。
fn attr(head: &str, key: &str) -> Option<String> {
    for line in head.lines() {
        let lower = line.to_ascii_lowercase();
        if !lower.starts_with("content-disposition:") {
            continue;
        }
        let needle = format!("{key}=\"");
        if let Some(pos) = lower.find(&needle) {
            let rest = &line[pos + needle.len()..];
            if let Some(end) = rest.find('"') {
                return Some(rest[..end].to_string());
            }
        }
    }
    None
}

fn find_subslice(hay: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || hay.len() < needle.len() {
        return None;
    }
    (0..=hay.len() - needle.len()).find(|&i| &hay[i..i + needle.len()] == needle)
}
