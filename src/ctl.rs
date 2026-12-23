//! コマンドラインのクライアント（`toboe ctl ...`）。
//!
//! HTTPS + mTLS で、toboe の API を呼ぶ。1 リクエストごとに接続する（HTTP/1.1）。
//! 画面・問い合わせ・イベントの内容は、標準出力に出すだけで、ファイルには書かない。
//! 秘密鍵は、読むだけで、表示しない。

use std::io::Write;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use http_body_util::{BodyExt, Full};
use hyper::body::{Bytes, Incoming};
use hyper::{Method, Request, Response};
use hyper_util::rt::TokioIo;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName};
use rustls::{ClientConfig, RootCertStore};
use serde_json::{Value, json};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;

use crate::bundle::{self, Bundle};
use crate::logging::Redacted;

pub const CTL_USAGE: &str = "\
usage: toboe ctl [options] <command> [args]

options (or the environment variable in brackets):
  --url <host:port|https://host:port>   [TOBOE_URL]
  --cert <pem>   client certificate      [TOBOE_CERT]
  --key <pem>    client private key      [TOBOE_KEY]
  --ca <pem>     CA that signed the server certificate  [TOBOE_CA]
  --server-name <name>   name in the server certificate (default: the host of --url)
  --json         print the raw JSON of the response

  [TOBOE_CLIENT]   all of url, ca, cert and key in one string (from `toboe cert bundle`).
                   The options and variables above win over it. Keep it secret: it holds the private key.

commands:
  profiles                              list the profiles you may start
  ls                                    list sessions
  start <profile> <workspace> [--name <name>]
  show <id>
  prompt <id> <text | ->                send a prompt ('-' reads standard input)
  screen <id>
  inquiries <id>                        list open inquiries (blocked prompts)
  answer <id> <inquiry-id | latest> <key>...    e.g. answer ses_.. latest 1
  answer <id> <inquiry-id | latest> --option <option-id>   ACP sessions (see `inquiries`)
  keys <id> <key>...                    raw keys (needs allow_keys)
  stop <id>
  events [<id>] [--no-reconnect] [--last-event-id <id>]   follow events (all sessions without <id>)
";

#[derive(Debug, thiserror::Error)]
pub enum CtlError {
    /// 使い方の誤り（使い方を一緒に表示する）。
    #[error("{0}")]
    Usage(String),
    #[error("{0}")]
    Failed(String),
    /// サーバが、エラーを返した。
    #[error("HTTP {status} {code}: {message}")]
    Api {
        status: u16,
        code: String,
        message: String,
    },
}

fn usage(s: impl Into<String>) -> CtlError {
    CtlError::Usage(s.into())
}
fn failed(s: impl Into<String>) -> CtlError {
    CtlError::Failed(s.into())
}

/// PEM の置き場所。
pub enum Pem {
    File(PathBuf),
    /// `TOBOE_CLIENT` から取り出したもの。
    Text(Redacted<String>),
}

impl Pem {
    fn read(&self, what: &str) -> Result<Vec<u8>, CtlError> {
        match self {
            Self::File(p) => std::fs::read(p)
                .map_err(|e| failed(format!("cannot read {what} ({}): {e}", p.display()))),
            Self::Text(t) => Ok(t.0.clone().into_bytes()),
        }
    }
}

pub struct Opts {
    pub addr: String,
    pub server_name: String,
    pub ca: Pem,
    pub cert: Pem,
    pub key: Pem,
}

pub struct Ctl {
    addr: String,
    host: String,
    name: ServerName<'static>,
    connector: TlsConnector,
}

pub struct Reply {
    pub status: u16,
    pub body: String,
}

impl Ctl {
    pub fn new(o: &Opts) -> Result<Self, CtlError> {
        let read = |what: &str, e: rustls::pki_types::pem::Error| {
            failed(format!("cannot read {what}: {e}"))
        };
        let mut roots = RootCertStore::empty();
        for c in CertificateDer::pem_slice_iter(&o.ca.read("--ca")?) {
            roots
                .add(c.map_err(|e| read("--ca", e))?)
                .map_err(|e| failed(format!("--ca: {e}")))?;
        }
        let chain = CertificateDer::pem_slice_iter(&o.cert.read("--cert")?)
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| read("--cert", e))?;
        let key =
            PrivateKeyDer::from_pem_slice(&o.key.read("--key")?).map_err(|e| read("--key", e))?;
        #[allow(deprecated)]
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let config = ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .map_err(|e| failed(e.to_string()))?
            .with_root_certificates(roots)
            .with_client_auth_cert(chain, key)
            .map_err(|e| failed(format!("client certificate and key: {e}")))?;
        let (host, port) = split_addr(&o.addr)?;
        let name = ServerName::try_from(o.server_name.clone())
            .map_err(|_| failed("invalid --server-name"))?;
        Ok(Self {
            addr: format!("{host}:{port}"),
            host: format!("{host}:{port}"),
            name,
            connector: TlsConnector::from(Arc::new(config)),
        })
    }

    async fn send(
        &self,
        method: Method,
        path: &str,
        body: Option<&Value>,
        idempotency: Option<&str>,
        last_event_id: Option<&str>,
    ) -> Result<Response<Incoming>, CtlError> {
        let tcp = tokio::time::timeout(Duration::from_secs(10), TcpStream::connect(&self.addr))
            .await
            .map_err(|_| failed(format!("connecting to {} timed out", self.addr)))?
            .map_err(|e| failed(format!("cannot connect to {}: {e}", self.addr)))?;
        let tls = self
            .connector
            .connect(self.name.clone(), tcp)
            .await
            .map_err(|e| failed(format!("TLS handshake failed: {e}")))?;
        let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(tls))
            .await
            .map_err(|e| failed(e.to_string()))?;
        tokio::spawn(async move {
            let _ = conn.await;
        });
        let mut req = Request::builder()
            .method(method)
            .uri(path)
            .header("host", &self.host)
            .header("connection", "close");
        if let Some(k) = idempotency {
            req = req.header("idempotency-key", k);
        }
        if let Some(k) = last_event_id {
            req = req.header("last-event-id", k);
        }
        let payload = match body {
            Some(v) => {
                req = req.header("content-type", "application/json");
                serde_json::to_vec(v).expect("json serializes")
            }
            None => Vec::new(),
        };
        let req = req
            .body(Full::new(Bytes::from(payload)))
            .map_err(|e| failed(e.to_string()))?;
        sender
            .send_request(req)
            .await
            .map_err(|e| failed(format!("request failed: {e}")))
    }

    /// 1 回の呼び出し。2xx 以外は、`CtlError::Api`。
    pub async fn call(
        &self,
        method: Method,
        path: &str,
        body: Option<&Value>,
        idempotency: Option<&str>,
    ) -> Result<Reply, CtlError> {
        let resp = self.send(method, path, body, idempotency, None).await?;
        let status = resp.status().as_u16();
        let bytes = resp
            .into_body()
            .collect()
            .await
            .map_err(|e| failed(format!("reading the response failed: {e}")))?
            .to_bytes();
        let text = String::from_utf8_lossy(&bytes).into_owned();
        if (200..300).contains(&status) {
            return Ok(Reply { status, body: text });
        }
        let parsed: Option<Value> = serde_json::from_str(&text).ok();
        let field = |k: &str| {
            parsed
                .as_ref()
                .and_then(|v| v["error"][k].as_str())
                .map(str::to_string)
        };
        Err(CtlError::Api {
            status,
            code: field("code").unwrap_or_else(|| "error".into()),
            message: field("message").unwrap_or_else(|| text.chars().take(200).collect()),
        })
    }

    /// イベントの流れを読み、1 件ずつ `on_event(id, event, data)` に渡す。接続が閉じたら、返る。
    pub async fn stream(
        &self,
        path: &str,
        last_event_id: Option<&str>,
        mut on_event: impl FnMut(Option<&str>, &str, &str) -> bool,
    ) -> Result<(), CtlError> {
        let resp = self
            .send(Method::GET, path, None, None, last_event_id)
            .await?;
        let status = resp.status().as_u16();
        if !(200..300).contains(&status) {
            let bytes = resp
                .into_body()
                .collect()
                .await
                .map(|b| b.to_bytes())
                .unwrap_or_default();
            let v: Option<Value> = serde_json::from_slice(&bytes).ok();
            return Err(CtlError::Api {
                status,
                code: v
                    .as_ref()
                    .and_then(|v| v["error"]["code"].as_str())
                    .unwrap_or("error")
                    .into(),
                message: v
                    .as_ref()
                    .and_then(|v| v["error"]["message"].as_str())
                    .unwrap_or("")
                    .into(),
            });
        }
        let mut body = resp.into_body();
        let mut buf = String::new();
        let (mut id, mut event, mut data) = (None::<String>, String::new(), Vec::<String>::new());
        while let Some(frame) = body.frame().await {
            let frame = frame.map_err(|e| failed(format!("stream error: {e}")))?;
            let Some(chunk) = frame.data_ref() else {
                continue;
            };
            buf.push_str(&String::from_utf8_lossy(chunk));
            while let Some(pos) = buf.find('\n') {
                let line: String = buf.drain(..=pos).collect();
                let line = line.trim_end_matches(['\n', '\r']);
                if line.is_empty() {
                    if !event.is_empty() || !data.is_empty() {
                        let keep = on_event(id.as_deref(), &event, &data.join("\n"));
                        if !keep {
                            return Ok(());
                        }
                    }
                    event.clear();
                    data.clear();
                } else if let Some(v) = line.strip_prefix("id:") {
                    id = Some(v.trim_start().to_string());
                } else if let Some(v) = line.strip_prefix("event:") {
                    event = v.trim_start().to_string();
                } else if let Some(v) = line.strip_prefix("data:") {
                    data.push(v.strip_prefix(' ').unwrap_or(v).to_string());
                }
            }
        }
        Ok(())
    }
}

fn split_addr(url: &str) -> Result<(String, u16), CtlError> {
    let rest = url.strip_prefix("https://").unwrap_or(url);
    if rest.starts_with("http://") {
        return Err(usage("--url must be https (toboe only speaks mTLS)"));
    }
    let rest = rest.trim_end_matches('/');
    let (host, port) = rest
        .rsplit_once(':')
        .ok_or_else(|| usage("--url needs a port (host:port)"))?;
    let port = port
        .parse::<u16>()
        .map_err(|_| usage("--url has an invalid port"))?;
    if host.is_empty() || host.contains('/') {
        return Err(usage("--url must be host:port"));
    }
    Ok((host.trim_matches(['[', ']']).to_string(), port))
}

struct Parsed {
    opts: Vec<(String, String)>,
    json: bool,
    rest: Vec<String>,
}

/// この一式で、接続の準備ができるか（つながるかどうかは、見ない）。
pub fn check_bundle(b: &Bundle) -> Result<(), CtlError> {
    let text = |t: &String| Pem::Text(Redacted(t.clone()));
    let (host, _) = split_addr(&b.url)?;
    Ctl::new(&Opts {
        addr: b.url.clone(),
        server_name: host,
        ca: text(&b.ca),
        cert: text(&b.cert),
        key: text(&b.key),
    })
    .map(|_| ())
}

const VALUE_OPTS: &[&str] = &["url", "cert", "key", "ca", "server-name"];

/// 先頭の共通オプションを取り出す。コマンドの後ろのオプション（`--name` など）は、そのまま渡す。
fn split_global(args: &[String]) -> Result<Parsed, CtlError> {
    let mut p = Parsed {
        opts: vec![],
        json: false,
        rest: vec![],
    };
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        match a.strip_prefix("--") {
            Some("json") => p.json = true,
            Some(name) if VALUE_OPTS.contains(&name) => {
                let v = args
                    .get(i + 1)
                    .ok_or_else(|| usage(format!("{a} needs a value")))?;
                p.opts.push((name.to_string(), v.clone()));
                i += 1;
            }
            _ => {
                p.rest = args[i..].to_vec();
                return Ok(p);
            }
        }
        i += 1;
    }
    Ok(p)
}

fn opt(p: &Parsed, name: &str, env: &str) -> Option<String> {
    p.opts
        .iter()
        .find(|(k, _)| k == name)
        .map(|(_, v)| v.clone())
        .or_else(|| std::env::var(env).ok().filter(|v| !v.is_empty()))
}

fn session_path(id: &str, tail: &str) -> Result<String, CtlError> {
    // サーバの形式（`ses_` と小文字・数字）だけ。パスに、勝手な文字を入れない
    if crate::runtime::SessionId::parse(id).is_none() {
        return Err(usage(format!("{id:?} is not a session id (ses_...)")));
    }
    Ok(format!("/v1/sessions/{id}{tail}"))
}

fn pretty(body: &str) -> String {
    serde_json::from_str::<Value>(body)
        .and_then(|v| serde_json::to_string_pretty(&v))
        .unwrap_or_else(|_| body.to_string())
}

fn s<'a>(v: &'a Value, k: &str) -> &'a str {
    v[k].as_str().unwrap_or("-")
}

/// `toboe ctl ...` の実体。出力は `out` に書く。
pub async fn run(args: &[String], out: &mut dyn Write) -> Result<(), CtlError> {
    let p = split_global(args)?;
    let Some((cmd, rest)) = p.rest.split_first() else {
        return Err(usage("a command is required"));
    };
    let b = match std::env::var(bundle::ENV).ok().filter(|v| !v.is_empty()) {
        Some(v) => Some(
            Bundle::decode(&v).map_err(|e| failed(format!("cannot use {}: {e}", bundle::ENV)))?,
        ),
        None => None,
    };
    let missing = |name: &str, env: &str| {
        usage(format!(
            "--{name} (or {env}, or {}) is required",
            bundle::ENV
        ))
    };
    let url = opt(&p, "url", "TOBOE_URL")
        .or_else(|| b.as_ref().map(|b| b.url.clone()))
        .ok_or_else(|| missing("url", "TOBOE_URL"))?;
    let (cert, key) = (opt(&p, "cert", "TOBOE_CERT"), opt(&p, "key", "TOBOE_KEY"));
    // 証明書と鍵は、組で使う。片方だけを差し替えると、分かりにくい失敗になる
    if b.is_some() && cert.is_some() != key.is_some() {
        return Err(usage(format!(
            "give both --cert and --key (TOBOE_CERT and TOBOE_KEY) to replace the ones in {}",
            bundle::ENV
        )));
    }
    let pem = |file: Option<String>, inner: Option<&String>, name: &str, env: &str| {
        file.map(|f| Pem::File(f.into()))
            .or_else(|| inner.map(|t| Pem::Text(Redacted(t.clone()))))
            .ok_or_else(|| missing(name, env))
    };
    let (host, _) = split_addr(&url)?;
    let ctl = Ctl::new(&Opts {
        addr: url,
        server_name: opt(&p, "server-name", "TOBOE_SERVER_NAME").unwrap_or(host),
        ca: pem(
            opt(&p, "ca", "TOBOE_CA"),
            b.as_ref().map(|b| &b.ca),
            "ca",
            "TOBOE_CA",
        )?,
        cert: pem(cert, b.as_ref().map(|b| &b.cert), "cert", "TOBOE_CERT")?,
        key: pem(key, b.as_ref().map(|b| &b.key), "key", "TOBOE_KEY")?,
    })?;
    let w = |e: std::io::Error| failed(format!("cannot write the output: {e}"));
    let get = |path: String| {
        let ctl = &ctl;
        async move { ctl.call(Method::GET, &path, None, None).await }
    };
    // 再送しても二重に実行されないように、操作ごとに新しいキーを付ける（設計 8.3）
    let key = || format!("ctl-{}", uuid::Uuid::now_v7().simple());

    match cmd.as_str() {
        "profiles" => {
            let r = get("/v1/profiles".into()).await?;
            if p.json {
                return writeln!(out, "{}", pretty(&r.body)).map_err(w);
            }
            let v: Value = serde_json::from_str(&r.body).map_err(|e| failed(e.to_string()))?;
            for x in v["profiles"].as_array().into_iter().flatten() {
                writeln!(
                    out,
                    "{}\t{}\t{}",
                    s(x, "name"),
                    s(x, "agent"),
                    s(x, "permission_mode")
                )
                .map_err(w)?;
            }
            Ok(())
        }
        "ls" => {
            let r = get("/v1/sessions".into()).await?;
            if p.json {
                return writeln!(out, "{}", pretty(&r.body)).map_err(w);
            }
            let v: Value = serde_json::from_str(&r.body).map_err(|e| failed(e.to_string()))?;
            for x in v["sessions"].as_array().into_iter().flatten() {
                writeln!(
                    out,
                    "{}\t{}\t{}\t{}\t{}",
                    s(x, "id"),
                    s(x, "status"),
                    s(x, "profile"),
                    s(x, "workspace"),
                    x["name"].as_str().unwrap_or("")
                )
                .map_err(w)?;
            }
            Ok(())
        }
        "start" => {
            let [profile, workspace, extra @ ..] = rest else {
                return Err(usage("usage: start <profile> <workspace> [--name <name>]"));
            };
            let name = match extra {
                [] => None,
                [f, n] if f == "--name" => Some(n.clone()),
                _ => return Err(usage("usage: start <profile> <workspace> [--name <name>]")),
            };
            let mut body = json!({ "profile": profile, "workspace": workspace });
            if let Some(n) = name {
                body["name"] = json!(n);
            }
            let r = ctl
                .call(Method::POST, "/v1/sessions", Some(&body), Some(&key()))
                .await?;
            if p.json {
                return writeln!(out, "{}", pretty(&r.body)).map_err(w);
            }
            let v: Value = serde_json::from_str(&r.body).map_err(|e| failed(e.to_string()))?;
            writeln!(out, "{}", s(&v, "id")).map_err(w)
        }
        "show" => {
            let [id] = rest else {
                return Err(usage("usage: show <id>"));
            };
            writeln!(out, "{}", pretty(&get(session_path(id, "")?).await?.body)).map_err(w)
        }
        "prompt" => {
            let [id, text] = rest else {
                return Err(usage("usage: prompt <id> <text | ->"));
            };
            let text = if text == "-" {
                let mut t = String::new();
                std::io::Read::read_to_string(&mut std::io::stdin(), &mut t)
                    .map_err(|e| failed(format!("cannot read standard input: {e}")))?;
                t
            } else {
                text.clone()
            };
            let r = ctl
                .call(
                    Method::POST,
                    &session_path(id, "/prompts")?,
                    Some(&json!({ "text": text })),
                    Some(&key()),
                )
                .await?;
            writeln!(out, "{}", pretty(&r.body)).map_err(w)
        }
        "screen" => {
            let [id] = rest else {
                return Err(usage("usage: screen <id>"));
            };
            let r = get(session_path(id, "/screen")?).await?;
            if p.json {
                return writeln!(out, "{}", pretty(&r.body)).map_err(w);
            }
            let v: Value = serde_json::from_str(&r.body).map_err(|e| failed(e.to_string()))?;
            writeln!(out, "{}", v["text"].as_str().unwrap_or("")).map_err(w)
        }
        "inquiries" => {
            let [id] = rest else {
                return Err(usage("usage: inquiries <id>"));
            };
            let r = get(session_path(id, "/inquiries")?).await?;
            if p.json {
                return writeln!(out, "{}", pretty(&r.body)).map_err(w);
            }
            let v: Value = serde_json::from_str(&r.body).map_err(|e| failed(e.to_string()))?;
            for q in v["inquiries"].as_array().into_iter().flatten() {
                writeln!(
                    out,
                    "== {} ({})\n{}",
                    s(q, "id"),
                    s(q, "status"),
                    s(q, "screen")
                )
                .map_err(w)?;
                for o in q["options"].as_array().into_iter().flatten() {
                    writeln!(
                        out,
                        "   option {} - {} ({})",
                        s(o, "id"),
                        s(o, "name"),
                        s(o, "kind")
                    )
                    .map_err(w)?;
                }
            }
            Ok(())
        }
        "answer" => {
            let [id, which, keys @ ..] = rest else {
                return Err(usage(
                    "usage: answer <id> <inquiry-id | latest> <key>... | --option <option-id>",
                ));
            };
            let body = match keys {
                [] => return Err(usage("answer needs at least one key or --option")),
                [flag, opt] if flag == "--option" => json!({ "option_id": opt }),
                k if k.iter().any(|x| x.starts_with("--")) => {
                    return Err(usage("use either keys or a single --option <option-id>"));
                }
                k => json!({ "keys": k }),
            };
            let iid = if which == "latest" {
                let r = get(session_path(id, "/inquiries")?).await?;
                let v: Value = serde_json::from_str(&r.body).map_err(|e| failed(e.to_string()))?;
                let list = v["inquiries"].as_array().cloned().unwrap_or_default();
                match list.last() {
                    Some(q) => s(q, "id").to_string(),
                    None => {
                        return Err(failed(
                            "no open inquiry (the session is not waiting for an answer)",
                        ));
                    }
                }
            } else {
                which.clone()
            };
            let r = ctl
                .call(
                    Method::POST,
                    &session_path(id, &format!("/inquiries/{iid}"))?,
                    Some(&body),
                    None,
                )
                .await?;
            writeln!(out, "{}", pretty(&r.body)).map_err(w)
        }
        "keys" => {
            let [id, keys @ ..] = rest else {
                return Err(usage("usage: keys <id> <key>..."));
            };
            if keys.is_empty() {
                return Err(usage("keys needs at least one key"));
            }
            let r = ctl
                .call(
                    Method::POST,
                    &session_path(id, "/keys")?,
                    Some(&json!({ "keys": keys })),
                    None,
                )
                .await?;
            writeln!(out, "{}", pretty(&r.body)).map_err(w)
        }
        "stop" => {
            let [id] = rest else {
                return Err(usage("usage: stop <id>"));
            };
            let r = ctl
                .call(Method::DELETE, &session_path(id, "")?, None, None)
                .await?;
            writeln!(out, "{}", pretty(&r.body)).map_err(w)
        }
        "events" => events(&ctl, rest, p.json, out).await,
        other => Err(usage(format!("unknown command: {other}"))),
    }
}

async fn events(
    ctl: &Ctl,
    rest: &[String],
    raw: bool,
    out: &mut dyn Write,
) -> Result<(), CtlError> {
    let mut id = None;
    let mut reconnect = true;
    let mut last: Option<String> = None;
    let mut it = rest.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--no-reconnect" => reconnect = false,
            "--last-event-id" => {
                last = Some(
                    it.next()
                        .ok_or_else(|| usage("--last-event-id needs a value"))?
                        .clone(),
                );
            }
            x if x.starts_with("--") => return Err(usage(format!("unknown option: {x}"))),
            x if id.is_none() => id = Some(x.to_string()),
            _ => {
                return Err(usage(
                    "usage: events [<id>] [--no-reconnect] [--last-event-id <id>]",
                ));
            }
        }
    }
    let path = match &id {
        Some(id) => session_path(id, "/events")?,
        None => "/v1/events".to_string(),
    };
    loop {
        let mut write_err = None;
        let mut ended = false;
        let from = last.clone();
        let result = ctl
            .stream(&path, from.as_deref(), |eid, event, data| {
                if let Some(e) = eid {
                    last = Some(e.to_string());
                }
                let line = if raw {
                    json!({ "id": eid, "event": event, "data": serde_json::from_str::<Value>(data).unwrap_or(json!(data)) }).to_string()
                } else {
                    format!("{event}\t{}", data.replace('\n', " "))
                };
                if let Err(e) = writeln!(out, "{line}").and_then(|()| out.flush()) {
                    write_err = Some(e);
                    return false;
                }
                // 1 つのセッションを見ているときは、終了で終わる
                if id.is_some() && event == "exit" {
                    ended = true;
                    return false;
                }
                true
            })
            .await;
        if let Some(e) = write_err {
            return Err(failed(format!("cannot write the output: {e}")));
        }
        if ended || !reconnect {
            return result;
        }
        // 切れたら、最後に受け取った ID から、つなぎ直す
        match result {
            Err(CtlError::Api { .. }) => return result,
            _ => tokio::time::sleep(Duration::from_secs(1)).await,
        }
    }
}
