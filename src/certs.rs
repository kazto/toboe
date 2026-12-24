//! 証明書の発行と、許可リストの編集（`toboe cert ...`。設計 5.2）。
//!
//! - `issue`: CA で、端末のクライアント証明書を署名する。端末の秘密鍵は、ここで作り、ファイルに書く（0600）。
//!   CA の秘密鍵は、読むだけで、どこにも書かない
//! - `fingerprint`: 証明書の公開鍵（SPKI）の SHA-256。許可リストに書く値
//! - 設定ファイルの編集は、コメントや書式を保ち、書く前に、設定として正しいか確かめる

use std::io::{IsTerminal, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use rcgen::{
    CertificateParams, DnType, ExtendedKeyUsagePurpose, Issuer, KeyPair, KeyUsagePurpose,
    PublicKeyData,
};
use time::OffsetDateTime;
use toml_edit::{DocumentMut, Item, Table, value};

use crate::auth::spki_sha256;
use crate::bundle::Bundle;
use crate::config::{Config, Spki, valid_client_name};

#[derive(Debug, thiserror::Error)]
pub enum CertError {
    #[error("{0}")]
    Invalid(String),
    #[error("cannot read {path}: {source}")]
    Read {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("cannot write {path}: {source}")]
    Write {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("certificate error: {0}")]
    Cert(String),
}

pub(crate) fn invalid(s: impl Into<String>) -> CertError {
    CertError::Invalid(s.into())
}

pub struct Issued {
    pub cert_pem: String,
    pub key_pem: String,
    pub spki: Spki,
}

/// 端末の鍵を作り、CA で署名した証明書を返す。
///
/// CA の鍵が CA の証明書のものでなければ、拒否する（別の CA の鍵で署名した、使えない証明書を作らない）。
pub fn issue(
    name: &str,
    ca_cert_pem: &str,
    ca_key_pem: &str,
    days: u32,
) -> Result<Issued, CertError> {
    if !valid_client_name(name) {
        return Err(invalid("name must be 1-64 characters of [A-Za-z0-9._-]"));
    }
    if !(1..=3650).contains(&days) {
        return Err(invalid("days must be in 1..=3650"));
    }
    let ca_key = KeyPair::from_pem(ca_key_pem).map_err(|e| {
        CertError::Cert(format!(
            "CA key: {e} (it must be an unencrypted PKCS#8 PEM, `BEGIN PRIVATE KEY`; \
convert with: openssl pkcs8 -topk8 -nocrypt -in old.key -out ca.key)"
        ))
    })?;
    // 鍵と証明書の対応を確かめる
    let (_, der) = x509_parser::pem::parse_x509_pem(ca_cert_pem.as_bytes())
        .map_err(|e| CertError::Cert(format!("CA certificate: {e}")))?;
    let (_, ca) = x509_parser::parse_x509_certificate(&der.contents)
        .map_err(|e| CertError::Cert(format!("CA certificate: {e}")))?;
    if ca.tbs_certificate.subject_pki.raw != ca_key.subject_public_key_info().as_slice() {
        return Err(invalid("the CA key does not belong to the CA certificate"));
    }
    if !ca.is_ca() {
        return Err(invalid("the CA certificate is not a CA (basicConstraints)"));
    }
    let issuer = Issuer::from_ca_cert_pem(ca_cert_pem, &ca_key)
        .map_err(|e| CertError::Cert(format!("CA certificate: {e}")))?;

    let mut params =
        CertificateParams::new(Vec::<String>::new()).map_err(|e| CertError::Cert(e.to_string()))?;
    params.distinguished_name.push(DnType::CommonName, name);
    params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ClientAuth];
    params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
    let now = OffsetDateTime::now_utc();
    // 時計のずれを見込んで、少し前から有効にする
    params.not_before = now - time::Duration::minutes(5);
    params.not_after = now + time::Duration::days(i64::from(days));

    let key = KeyPair::generate().map_err(|e| CertError::Cert(e.to_string()))?;
    let cert = params
        .signed_by(&key, &issuer)
        .map_err(|e| CertError::Cert(e.to_string()))?;
    let spki = spki_sha256(cert.der()).map_err(|e| CertError::Cert(e.to_string()))?;
    Ok(Issued {
        cert_pem: cert.pem(),
        key_pem: key.serialize_pem(),
        spki,
    })
}

/// PEM の証明書から、公開鍵（SPKI）の SHA-256 を求める。
pub fn fingerprint_pem(pem: &str) -> Result<Spki, CertError> {
    let (_, der) = x509_parser::pem::parse_x509_pem(pem.as_bytes())
        .map_err(|e| CertError::Cert(e.to_string()))?;
    spki_sha256(&der.contents).map_err(|e| CertError::Cert(e.to_string()))
}

/// `[[clients]]` に端末を足した設定を返す。名前と指紋が重複していたら、断る。
pub fn add_client(text: &str, name: &str, spki: &Spki) -> Result<String, CertError> {
    let mut doc: DocumentMut = text.parse().map_err(|e| invalid(format!("config: {e}")))?;
    let clients = doc
        .entry("clients")
        .or_insert(Item::ArrayOfTables(Default::default()))
        .as_array_of_tables_mut()
        .ok_or_else(|| invalid("config: `clients` is not an array of tables"))?;
    for c in clients.iter() {
        if c.get("name").and_then(|v| v.as_str()) == Some(name) {
            return Err(invalid(format!("a client named {name:?} already exists")));
        }
        if c.get("spki_sha256")
            .and_then(|v| v.as_str())
            .is_some_and(|s| {
                s.strip_prefix("sha256:")
                    .unwrap_or(s)
                    .eq_ignore_ascii_case(&spki.to_string())
            })
        {
            return Err(invalid("a client with this fingerprint already exists"));
        }
    }
    let mut t = Table::new();
    t.insert("name", value(name));
    t.insert("spki_sha256", value(spki.to_string()));
    clients.push(t);
    checked(doc.to_string())
}

/// `[[clients]]` から、端末を外した設定を返す。
pub fn remove_client(text: &str, name: &str) -> Result<(String, Spki), CertError> {
    let mut doc: DocumentMut = text.parse().map_err(|e| invalid(format!("config: {e}")))?;
    let clients = doc
        .get_mut("clients")
        .and_then(Item::as_array_of_tables_mut)
        .ok_or_else(|| invalid("config has no [[clients]]"))?;
    let i = clients
        .iter()
        .position(|c| c.get("name").and_then(|v| v.as_str()) == Some(name))
        .ok_or_else(|| invalid(format!("no client named {name:?}")))?;
    let spki = clients
        .get(i)
        .and_then(|c| c.get("spki_sha256"))
        .and_then(|v| v.as_str())
        .and_then(|s| s.parse::<Spki>().ok())
        .ok_or_else(|| invalid("the client has no readable spki_sha256"))?;
    clients.remove(i);
    Ok((checked(doc.to_string())?, spki))
}

/// 設定として正しいことを確かめて返す（壊れた設定を書かない）。
pub(crate) fn checked(text: String) -> Result<String, CertError> {
    Config::parse(&text)
        .map_err(|e| invalid(format!("the edited config would be invalid: {e}")))?;
    Ok(text)
}

/// 所有者と権限を保ったまま、設定ファイルを置き換える（同じディレクトリに書いてから、rename する）。
pub fn replace_file(path: &Path, text: &str) -> Result<(), CertError> {
    let werr = |source| CertError::Write {
        path: path.to_path_buf(),
        source,
    };
    let meta = std::fs::metadata(path).map_err(werr)?;
    let tmp = path.with_extension(format!("tmp{}", std::process::id()));
    let result = (|| {
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(meta.mode() & 0o777)
            .open(&tmp)?;
        std::os::unix::fs::chown(&tmp, Some(meta.uid()), Some(meta.gid()))?;
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(meta.mode() & 0o777))?;
        f.write_all(text.as_bytes())?;
        f.sync_all()?;
        std::fs::rename(&tmp, path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result.map_err(werr)
}

/// 新しいファイルを、所有者だけが読める権限で作る。すでにあれば、上書きしない。
pub fn write_new(path: &Path, contents: &str, mode: u32) -> Result<(), CertError> {
    write_new_bytes(path, contents.as_bytes(), mode)
}

fn write_new_bytes(path: &Path, contents: &[u8], mode: u32) -> Result<(), CertError> {
    let werr = |source| CertError::Write {
        path: path.to_path_buf(),
        source,
    };
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(mode)
        .open(path)
        .map_err(werr)?;
    f.write_all(contents).map_err(werr)?;
    // create の mode は umask で削られる。指定した権限に直す
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).map_err(werr)
}

pub fn read(path: &Path) -> Result<String, CertError> {
    std::fs::read_to_string(path).map_err(|source| CertError::Read {
        path: path.to_path_buf(),
        source,
    })
}

pub const CERT_USAGE: &str = "\
usage:
  toboe cert issue <name> --ca-cert <pem> --ca-key <pem> --out-dir <dir> [--days <n>] [--config <path>]
      sign a client certificate with the CA; writes <dir>/<name>.crt and <dir>/<name>.key (0600),
      prints the fingerprint; with --config, also adds the client to the allow list
  toboe cert fingerprint <cert.pem>
      print the SPKI SHA-256 to put in `spki_sha256`
  toboe cert revoke <name> --config <path>
      remove the client from the allow list (then reload: systemctl reload toboe.service)
  toboe cert bundle --url <host:port> --ca <pem> --cert <pem> --key <pem>
      print one string with everything a client needs; give it to `toboe ctl` as TOBOE_CLIENT.
      It contains the private key and is not encrypted: treat it as a secret
  toboe cert export <name> --cert <pem> --key <pem> --p12 <path> [--ca-cert <pem>] [--password-file <path>] [--aes]
      write a PKCS#12 file (0600) for a phone. The password is read twice from the terminal,
      or once from --password-file or standard input. It is not taken from arguments or the environment.
      Default encryption is legacy (3DES for the key, RC2 for certificates, SHA-1 MAC).
      --aes writes AES-256-CBC with PBKDF2 and HMAC-SHA256. Device acceptance is unverified (#10)
";

/// 位置引数と、`--名前 値` の組。
type Flags = (Vec<String>, Vec<(String, String)>);

fn flags(args: &[String], allowed: &[&str]) -> Result<Flags, CertError> {
    let mut pos = Vec::new();
    let mut named = Vec::new();
    let mut it = args.iter();
    while let Some(a) = it.next() {
        if let Some(flag) = a.strip_prefix("--") {
            if !allowed.contains(&flag) {
                return Err(invalid(format!("unknown option: {a}")));
            }
            let v = it
                .next()
                .ok_or_else(|| invalid(format!("{a} needs a value")))?;
            if named.iter().any(|(k, _)| k == flag) {
                return Err(invalid(format!("{a} given twice")));
            }
            named.push((flag.to_string(), v.clone()));
        } else {
            pos.push(a.clone());
        }
    }
    Ok((pos, named))
}

/// `toboe cert ...` の実体。出力は `out` に書く。
pub fn run(args: &[String], out: &mut dyn Write) -> Result<(), CertError> {
    let w = |e: std::io::Error| CertError::Write {
        path: PathBuf::from("<stdout>"),
        source: e,
    };
    let Some((cmd, rest)) = args.split_first() else {
        return Err(invalid(
            "a subcommand is required (issue, fingerprint, revoke, bundle, export)",
        ));
    };
    match cmd.as_str() {
        "fingerprint" => {
            let (pos, _) = flags(rest, &[])?;
            let [path] = pos.as_slice() else {
                return Err(invalid("usage: toboe cert fingerprint <cert.pem>"));
            };
            writeln!(out, "{}", fingerprint_pem(&read(Path::new(path))?)?).map_err(w)
        }
        "issue" => {
            let (pos, named) = flags(rest, &["ca-cert", "ca-key", "out-dir", "days", "config"])?;
            let get = |k: &str| named.iter().find(|(n, _)| n == k).map(|(_, v)| v.as_str());
            let [name] = pos.as_slice() else {
                return Err(invalid(
                    "usage: toboe cert issue <name> --ca-cert .. --ca-key .. --out-dir ..",
                ));
            };
            let need = |k: &str| get(k).ok_or_else(|| invalid(format!("--{k} is required")));
            let days = match get("days") {
                Some(d) => d
                    .parse::<u32>()
                    .map_err(|_| invalid("--days must be a number"))?,
                None => 365,
            };
            let issued = issue(
                name,
                &read(Path::new(need("ca-cert")?))?,
                &read(Path::new(need("ca-key")?))?,
                days,
            )?;
            // 設定の編集は、ファイルを書く前に確かめる（重複なら、何も作らない）
            let edit = match get("config") {
                Some(p) => {
                    let text = read(Path::new(p))?;
                    Some((PathBuf::from(p), add_client(&text, name, &issued.spki)?))
                }
                None => None,
            };
            let dir = Path::new(need("out-dir")?);
            let crt = dir.join(format!("{name}.crt"));
            let key = dir.join(format!("{name}.key"));
            // 鍵が先。鍵を書けなければ、証明書だけが残らない
            write_new(&key, &issued.key_pem, 0o600)?;
            if let Err(e) = write_new(&crt, &issued.cert_pem, 0o644) {
                let _ = std::fs::remove_file(&key);
                return Err(e);
            }
            writeln!(out, "certificate: {}", crt.display()).map_err(w)?;
            writeln!(out, "private key: {} (keep it secret)", key.display()).map_err(w)?;
            writeln!(out, "valid for {days} days").map_err(w)?;
            writeln!(out, "fingerprint: {}", issued.spki).map_err(w)?;
            match edit {
                Some((path, text)) => {
                    replace_file(&path, &text)?;
                    writeln!(
                        out,
                        "added to {} - reload with: systemctl reload toboe.service",
                        path.display()
                    )
                    .map_err(w)?;
                }
                None => {
                    writeln!(out, "\nadd this to the config, then reload:\n\n[[clients]]\nname = {name:?}\nspki_sha256 = \"{}\"", issued.spki).map_err(w)?;
                }
            }
            Ok(())
        }
        "revoke" => {
            let (pos, named) = flags(rest, &["config"])?;
            let [name] = pos.as_slice() else {
                return Err(invalid("usage: toboe cert revoke <name> --config <path>"));
            };
            let path = named
                .iter()
                .find(|(k, _)| k == "config")
                .map(|(_, v)| PathBuf::from(v))
                .ok_or_else(|| invalid("--config is required"))?;
            let (text, spki) = remove_client(&read(&path)?, name)?;
            replace_file(&path, &text)?;
            writeln!(
                out,
                "removed {name} (fingerprint {spki}) from {}",
                path.display()
            )
            .map_err(w)?;
            writeln!(
                out,
                "reload to apply and cut its open connections: systemctl reload toboe.service"
            )
            .map_err(w)
        }
        "bundle" => {
            let (pos, named) = flags(rest, &["url", "ca", "cert", "key"])?;
            if !pos.is_empty() {
                return Err(invalid(
                    "usage: toboe cert bundle --url .. --ca .. --cert .. --key ..",
                ));
            }
            let need = |k: &str| {
                named
                    .iter()
                    .find(|(n, _)| n == k)
                    .map(|(_, v)| v.as_str())
                    .ok_or_else(|| invalid(format!("--{k} is required")))
            };
            let pem = |k: &str| read(Path::new(need(k)?));
            let b = Bundle {
                url: need("url")?.to_string(),
                ca: pem("ca")?,
                cert: pem("cert")?,
                key: pem("key")?,
            };
            key_matches_cert(&b.cert, &b.key)?;
            // 使えない文字列を配らないように、接続に使う形にできることを確かめる
            crate::ctl::check_bundle(&b).map_err(|e| invalid(e.to_string()))?;
            writeln!(out, "{}", b.encode()).map_err(w)
        }
        "export" => export_cmd(rest, out),
        other => Err(invalid(format!("unknown subcommand: {other}"))),
    }
}

/// PKCS#12 の暗号化。既定は legacy。公式の利用者向け資料は方式を書いておらず、
/// Apple が公開している PKCS#12 の復号は SHA-1 の PKCS#12 PBE だけを受け付ける。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pbe {
    /// 3DES（鍵）と RC2（証明書）、MAC は SHA-1。`openssl pkcs12 -export -legacy`
    Legacy,
    /// AES-256-CBC + PBKDF2 + HMAC-SHA256。OpenSSL 3 以降の既定
    Aes,
}

/// 証明書と鍵が対応していることを確かめる。
fn key_matches_cert(cert_pem: &str, key_pem: &str) -> Result<(), CertError> {
    let key =
        KeyPair::from_pem(key_pem).map_err(|e| CertError::Cert(format!("private key: {e}")))?;
    let (_, der) = x509_parser::pem::parse_x509_pem(cert_pem.as_bytes())
        .map_err(|e| CertError::Cert(format!("certificate: {e}")))?;
    let (_, cert) = x509_parser::parse_x509_certificate(&der.contents)
        .map_err(|e| CertError::Cert(format!("certificate: {e}")))?;
    if cert.tbs_certificate.subject_pki.raw != key.subject_public_key_info().as_slice() {
        return Err(invalid(
            "the private key does not belong to the certificate",
        ));
    }
    Ok(())
}

fn normalize_password(raw: &str) -> Result<String, CertError> {
    let password = raw.strip_suffix('\n').unwrap_or(raw);
    let password = password.strip_suffix('\r').unwrap_or(password);
    if password.is_empty() {
        return Err(invalid("the PKCS#12 password must not be empty"));
    }
    if password.contains('\n') || password.contains('\0') {
        return Err(invalid("the PKCS#12 password must be a single line"));
    }
    Ok(password.to_string())
}

/// パスワードのファイルが、グループやほかの利用者にも開ける権限なら、その警告を返す。
fn password_file_warning(path: &Path, mode: u32) -> Option<String> {
    (mode & 0o077 != 0).then(|| {
        format!(
            "warning: {} is accessible by group or others (mode {:03o}); use chmod 600",
            path.display(),
            mode & 0o777
        )
    })
}

fn read_password_file(path: &Path) -> Result<String, CertError> {
    let text = std::fs::read_to_string(path).map_err(|source| CertError::Read {
        path: path.to_path_buf(),
        source,
    })?;
    if let Ok(meta) = std::fs::metadata(path)
        && let Some(w) = password_file_warning(path, meta.mode())
    {
        eprintln!("{w}");
    }
    normalize_password(&text)
}

fn read_password_stdin() -> Result<String, CertError> {
    let mut text = String::new();
    std::io::stdin()
        .read_line(&mut text)
        .map_err(|e| invalid(format!("cannot read the password from standard input: {e}")))?;
    normalize_password(&text)
}

/// エコーを切る前の端末の設定。シグナルのハンドラから読むので、Mutex は使えない。
struct SavedTerm(std::cell::UnsafeCell<std::mem::MaybeUninit<libc::termios>>);
// 書くのは、ハンドラを置く前（`TERM_ARMED` が偽のあいだ）だけ
unsafe impl Sync for SavedTerm {}
static SAVED_TERM: SavedTerm =
    SavedTerm(std::cell::UnsafeCell::new(std::mem::MaybeUninit::uninit()));
static TERM_ARMED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// 入力中に受けたら、端末の設定を戻してから終わるシグナル。
const RESTORE_ON: [libc::c_int; 4] = [libc::SIGINT, libc::SIGTERM, libc::SIGHUP, libc::SIGQUIT];

/// 端末の設定を戻し、既定の動きでシグナルを受け直す（tcsetattr・signal・raise は async-signal-safe）。
extern "C" fn restore_term_and_reraise(sig: libc::c_int) {
    unsafe {
        if TERM_ARMED.load(std::sync::atomic::Ordering::SeqCst) {
            libc::tcsetattr(
                libc::STDIN_FILENO,
                libc::TCSANOW,
                (*SAVED_TERM.0.get()).as_ptr(),
            );
        }
        libc::signal(sig, libc::SIG_DFL);
        // ハンドラの中ではこのシグナルは止められている。戻ったところで、既定の動き（終了）になる
        libc::raise(sig);
    }
}

/// エコーを切っているあいだだけ、シグナルで終わっても端末の設定を戻すハンドラを置く。
struct RestoreOnSignal {
    old: Vec<(libc::c_int, libc::sigaction)>,
}

impl RestoreOnSignal {
    fn arm(saved: &libc::termios) -> Self {
        unsafe {
            (*SAVED_TERM.0.get()).write(*saved);
        }
        TERM_ARMED.store(true, std::sync::atomic::Ordering::SeqCst);
        let mut old = Vec::new();
        for sig in RESTORE_ON {
            unsafe {
                // 呼び出し元が無視しているシグナル（`nohup` の SIGHUP など）は、無視されたままにする
                let mut prev: libc::sigaction = std::mem::zeroed();
                if libc::sigaction(sig, std::ptr::null(), &mut prev) != 0
                    || prev.sa_sigaction == libc::SIG_IGN
                {
                    continue;
                }
                let mut act: libc::sigaction = std::mem::zeroed();
                act.sa_sigaction = restore_term_and_reraise as *const () as libc::sighandler_t;
                libc::sigemptyset(&mut act.sa_mask);
                if libc::sigaction(sig, &act, &mut prev) == 0 {
                    old.push((sig, prev));
                }
            }
        }
        Self { old }
    }
}

impl Drop for RestoreOnSignal {
    fn drop(&mut self) {
        for (sig, prev) in &self.old {
            unsafe {
                libc::sigaction(*sig, prev, std::ptr::null_mut());
            }
        }
        TERM_ARMED.store(false, std::sync::atomic::Ordering::SeqCst);
    }
}

fn read_tty_line(prompt: &str) -> Result<String, CertError> {
    let mut stderr = std::io::stderr();
    write!(stderr, "{prompt}").map_err(|e| invalid(format!("cannot write the prompt: {e}")))?;
    stderr
        .flush()
        .map_err(|e| invalid(format!("cannot write the prompt: {e}")))?;
    let fd = libc::STDIN_FILENO;
    let mut term = std::mem::MaybeUninit::<libc::termios>::uninit();
    if unsafe { libc::tcgetattr(fd, term.as_mut_ptr()) } != 0 {
        return Err(invalid("cannot read the terminal settings"));
    }
    let mut term = unsafe { term.assume_init() };
    let saved = term;
    term.c_lflag &= !libc::ECHO;
    // エコーを切る前に置く。Ctrl-C などで終わっても、エコーが切れたまま残らない
    let guard = RestoreOnSignal::arm(&saved);
    if unsafe { libc::tcsetattr(fd, libc::TCSAFLUSH, &term) } != 0 {
        return Err(invalid("cannot hide the password input"));
    }
    let mut line = String::new();
    let read = std::io::stdin().read_line(&mut line);
    let restored = unsafe { libc::tcsetattr(fd, libc::TCSAFLUSH, &saved) };
    drop(guard);
    let _ = writeln!(stderr);
    if restored != 0 {
        return Err(invalid("cannot restore the terminal settings"));
    }
    read.map_err(|e| invalid(format!("cannot read the password: {e}")))?;
    normalize_password(&line)
}

/// パスワードは、ファイル、標準入力、端末のどれかからだけ読む。引数と環境変数は使わない。
fn read_export_password(password_file: Option<&str>) -> Result<String, CertError> {
    if let Some(path) = password_file {
        return read_password_file(Path::new(path));
    }
    if !std::io::stdin().is_terminal() {
        return read_password_stdin();
    }
    let first = read_tty_line("PKCS#12 password: ")?;
    let second = read_tty_line("PKCS#12 password again: ")?;
    if first != second {
        return Err(invalid("the passwords do not match"));
    }
    Ok(first)
}

/// 親の側では close-on-exec のパイプを作る。読む側は、子（openssl）でだけ close-on-exec を外す。
fn cloexec_pipe() -> std::io::Result<(std::os::fd::OwnedFd, std::fs::File)> {
    use std::os::fd::FromRawFd;
    let mut fds = [0; 2];
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    let r = unsafe { std::os::fd::OwnedFd::from_raw_fd(fds[0]) };
    let w = unsafe { std::fs::File::from_raw_fd(fds[1]) };
    Ok((r, w))
}

/// 証明書と鍵を PKCS#12 にまとめて、新しいファイルへ 0600 で書く。パスワードと秘密鍵は出力しない。
pub fn export_p12(
    name: &str,
    cert_pem: &str,
    key_pem: &str,
    ca_pem: Option<&str>,
    password: &str,
    pbe: Pbe,
    out_path: &Path,
) -> Result<(), CertError> {
    export_p12_with(
        Path::new("openssl"),
        name,
        cert_pem,
        key_pem,
        ca_pem,
        password,
        pbe,
        out_path,
    )
}

/// `export_p12` の本体。`openssl` は、テストで差し替える。
///
/// 秘密鍵も証明書も、ファイルには書かない。openssl へは、すべてパイプで渡す：
/// 証明書は標準入力（`-in /dev/stdin`）、鍵と CA は別のパイプ（`/dev/fd/N`）、
/// パスワードも別のパイプ（`-passout fd:N`）。openssl は鍵と証明書を別々に読み直すので、
/// 鍵と証明書を 1 つの入力にまとめることはしない。出来上がった PKCS#12 は標準出力で受け取り、
/// 出力先には、最後に 1 回だけ（0600、上書きしない）書く。途中で止まっても、出力先には何も残らない。
#[allow(clippy::too_many_arguments)]
fn export_p12_with(
    openssl: &Path,
    name: &str,
    cert_pem: &str,
    key_pem: &str,
    ca_pem: Option<&str>,
    password: &str,
    pbe: Pbe,
    out_path: &Path,
) -> Result<(), CertError> {
    use std::os::fd::AsRawFd;
    use std::os::unix::process::CommandExt;

    if !valid_client_name(name) {
        return Err(invalid("name must be 1-64 characters of [A-Za-z0-9._-]"));
    }
    let password = normalize_password(password)?;
    key_matches_cert(cert_pem, key_pem)?;
    if out_path.exists() {
        return Err(CertError::Write {
            path: out_path.to_path_buf(),
            source: std::io::Error::new(std::io::ErrorKind::AlreadyExists, "already exists"),
        });
    }

    let pipe_err = |e: std::io::Error| CertError::Cert(format!("cannot make a pipe: {e}"));
    let (key_r, key_w) = cloexec_pipe().map_err(pipe_err)?;
    let (pw_r, pw_w) = cloexec_pipe().map_err(pipe_err)?;
    let ca = match ca_pem {
        Some(ca) => Some((cloexec_pipe().map_err(pipe_err)?, ca)),
        None => None,
    };
    let mut child_fds = vec![key_r.as_raw_fd(), pw_r.as_raw_fd()];

    let mut cmd = Command::new(openssl);
    cmd.args(["pkcs12", "-export", "-in", "/dev/stdin", "-inkey"])
        .arg(format!("/dev/fd/{}", key_r.as_raw_fd()))
        .args(["-name", name, "-passout"])
        .arg(format!("fd:{}", pw_r.as_raw_fd()));
    if let Some(((ca_r, _), _)) = &ca {
        cmd.arg("-certfile")
            .arg(format!("/dev/fd/{}", ca_r.as_raw_fd()));
        child_fds.push(ca_r.as_raw_fd());
    }
    match pbe {
        Pbe::Legacy => {
            cmd.args(["-legacy", "-macalg", "sha1"]);
        }
        // 既定に頼らない。OpenSSL 1.1 の既定は legacy で、黙って違う方式になる
        Pbe::Aes => {
            cmd.args([
                "-keypbe",
                "AES-256-CBC",
                "-certpbe",
                "AES-256-CBC",
                "-macalg",
                "sha256",
            ]);
        }
    }
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // 子の側でだけ、読む側のパイプの close-on-exec を外す（fcntl は async-signal-safe）
    unsafe {
        cmd.pre_exec(move || {
            for &fd in &child_fds {
                if libc::fcntl(fd, libc::F_SETFD, 0) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
            }
            Ok(())
        });
    }
    let mut child = cmd.spawn().map_err(|e| {
        CertError::Cert(format!("cannot run openssl (needed to write PKCS#12): {e}"))
    })?;
    // 親の側の読む口は閉じる（openssl が終われば、書く側は EPIPE で止まる）
    drop(key_r);
    drop(pw_r);
    let (ca_w, ca_pem) = match ca {
        Some(((ca_r, ca_w), pem)) => {
            drop(ca_r);
            (Some(ca_w), Some(pem))
        }
        None => (None, None),
    };
    let stdin = child.stdin.take();

    // openssl がどの順で読んでも詰まらないよう、入力はそれぞれ別のスレッドで書く
    let (output, wrote) = std::thread::scope(|sc| {
        let feed = |mut w: Box<dyn Write + Send>, bytes: Vec<u8>| {
            sc.spawn(move || w.write_all(&bytes).and_then(|()| w.flush()))
        };
        let mut writers = Vec::new();
        if let Some(stdin) = stdin {
            writers.push(feed(Box::new(stdin), cert_pem.as_bytes().to_vec()));
        }
        writers.push(feed(Box::new(key_w), key_pem.as_bytes().to_vec()));
        writers.push(feed(Box::new(pw_w), format!("{password}\n").into_bytes()));
        if let (Some(w), Some(pem)) = (ca_w, ca_pem) {
            writers.push(feed(Box::new(w), pem.as_bytes().to_vec()));
        }
        let output = child.wait_with_output();
        // 途中で止めても、残りのスレッドは scope の終わりで待たれる
        let wrote = writers.into_iter().try_for_each(|h| {
            h.join()
                .unwrap_or_else(|_| Err(std::io::Error::other("writer panicked")))
        });
        (output, wrote)
    });
    let output = output.map_err(|e| CertError::Cert(format!("openssl pkcs12 failed: {e}")))?;
    if !output.status.success() {
        let err = String::from_utf8_lossy(&output.stderr);
        let err = err.replace(&password, "[redacted]");
        return Err(CertError::Cert(format!(
            "openssl pkcs12 failed: {}",
            err.trim()
        )));
    }
    if let Err(e) = wrote {
        return Err(CertError::Cert(format!(
            "cannot pass the inputs to openssl: {e}"
        )));
    }
    if output.stdout.is_empty() {
        return Err(CertError::Cert("openssl pkcs12 wrote nothing".into()));
    }
    write_new_file(out_path, &output.stdout, 0o600)
}

/// `write_new_atomically` を、hard link で使う。
fn write_new_file(path: &Path, contents: &[u8], mode: u32) -> Result<(), CertError> {
    write_new_atomically(path, contents, mode, |a, b| std::fs::hard_link(a, b))
}

/// 新しいファイルへ、途中までの中身を残さずに書く。既にあるファイルは、上書きしない。
///
/// 同じディレクトリの一時的な名前（`.toboe-<uuid>.tmp`、`mode`、O_EXCL）に書き切ってから、hard link で `path` に置き、
/// 一時的な名前を消す。`rename` は上書きするので使わない（link は、既にあれば `AlreadyExists` で失敗する）。
/// hard link を使えないファイルシステム（FAT の USB メモリなど）では、`path` に直接 O_EXCL で書き、
/// 書けなければ消す。どの失敗でも、一時的な名前は残さない。`link` は、テストで差し替える。
fn write_new_atomically(
    path: &Path,
    contents: &[u8],
    mode: u32,
    link: impl Fn(&Path, &Path) -> std::io::Result<()>,
) -> Result<(), CertError> {
    let werr = |source| CertError::Write {
        path: path.to_path_buf(),
        source,
    };
    let dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    // 出力先の名前は入れない（長い名前でも、ファイル名の上限を超えないように）
    let tmp = dir.join(format!(".toboe-{}.tmp", uuid::Uuid::now_v7().simple()));
    let written = (|| {
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(mode)
            .open(&tmp)?;
        f.write_all(contents)?;
        f.sync_all()?;
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(mode))
    })();
    if let Err(e) = written {
        let _ = std::fs::remove_file(&tmp);
        return Err(werr(e));
    }
    let linked = link(&tmp, path);
    let _ = std::fs::remove_file(&tmp);
    match linked {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Err(werr(e)),
        // hard link を使えない。直接書き、途中で失敗したら消す
        Err(_) => {
            let r = write_new_bytes(path, contents, mode);
            if let Err(CertError::Write { source, .. }) = &r
                && source.kind() != std::io::ErrorKind::AlreadyExists
            {
                let _ = std::fs::remove_file(path);
            }
            r
        }
    }
}

fn export_cmd(args: &[String], out: &mut dyn Write) -> Result<(), CertError> {
    let w = |e: std::io::Error| CertError::Write {
        path: PathBuf::from("<stdout>"),
        source: e,
    };
    // `--aes` は値を取らない。ほかの `--名前 値` と分ける
    let mut rest = Vec::new();
    let mut aes = false;
    let mut it = args.iter();
    while let Some(a) = it.next() {
        if a == "--aes" {
            if aes {
                return Err(invalid("--aes given twice"));
            }
            aes = true;
        } else if a == "--password" || a.starts_with("--password=") {
            return Err(invalid(
                "the password is not taken from arguments; use the terminal, --password-file, or standard input",
            ));
        } else {
            rest.push(a.clone());
            if a.starts_with("--") {
                let v = it
                    .next()
                    .ok_or_else(|| invalid(format!("{a} needs a value")))?;
                rest.push(v.clone());
            }
        }
    }
    let (pos, named) = flags(&rest, &["cert", "key", "p12", "ca-cert", "password-file"])?;
    let [name] = pos.as_slice() else {
        return Err(invalid(
            "usage: toboe cert export <name> --cert <pem> --key <pem> --p12 <path>",
        ));
    };
    let get = |k: &str| named.iter().find(|(n, _)| n == k).map(|(_, v)| v.as_str());
    let need = |k: &str| get(k).ok_or_else(|| invalid(format!("--{k} is required")));
    let cert_pem = read(Path::new(need("cert")?))?;
    let key_pem = read(Path::new(need("key")?))?;
    let ca_pem = match get("ca-cert") {
        Some(p) => Some(read(Path::new(p))?),
        None => None,
    };
    let password = read_export_password(get("password-file"))?;
    let pbe = if aes { Pbe::Aes } else { Pbe::Legacy };
    let path = Path::new(need("p12")?);
    export_p12(
        name,
        &cert_pem,
        &key_pem,
        ca_pem.as_deref(),
        &password,
        pbe,
        path,
    )?;
    writeln!(out, "pkcs12: {} (keep it secret)", path.display()).map_err(w)?;
    writeln!(
        out,
        "encryption: {}",
        match pbe {
            Pbe::Legacy => "legacy (3DES, RC2, SHA-1)",
            Pbe::Aes => "AES-256-CBC, PBKDF2, HMAC-SHA256",
        }
    )
    .map_err(w)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ca() -> (String, String) {
        let mut params = CertificateParams::new(Vec::<String>::new()).unwrap();
        params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
        params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
        params
            .distinguished_name
            .push(DnType::CommonName, "test CA");
        let key = KeyPair::generate().unwrap();
        let cert = params.self_signed(&key).unwrap();
        (cert.pem(), key.serialize_pem())
    }

    fn have_openssl() -> bool {
        Command::new("openssl").arg("version").output().is_ok()
    }

    /// 本物の openssl の前に、引数・開いている fd・出力先のディレクトリの中身を記録する包み。
    /// openssl が動いているあいだ（実行の前と後）に、出力先に何があるかを書き残す。
    /// 引数に出た fd だけを本物の openssl に渡し、ほかは閉じる（漏れた書く側で、止まらずに落ちるように）。
    fn recording_openssl(dir: &Path, out_dir: &Path) -> (PathBuf, PathBuf) {
        let record = dir.join("record");
        let script = dir.join("openssl");
        std::fs::write(
            &script,
            format!(
                r#"#!/usr/bin/env python3
import os, re, subprocess, sys
rec, out = {rec:?}, {out:?}
args = sys.argv[1:]
# 開いている fd を、新しく開かずに調べる
fds = {{}}
for fd in range(3, 1024):
    try:
        st = os.fstat(fd)
        fds[fd] = (st.st_dev, st.st_ino)
    except OSError:
        pass
named = sorted({{int(m) for a in args for m in re.findall(r"^(?:/dev/fd/|fd:)(\d+)$", a)}})
# toboe が作ったパイプ（標準入出力と、引数に出た fd）。パイプの両端は、同じ inode を持つ
ours = {{fds[fd] for fd in named if fd in fds}}
for fd in (0, 1, 2):
    st = os.fstat(fd)
    ours.add((st.st_dev, st.st_ino))
# 漏れ：引数に出ていないのに、toboe のパイプにつながっている fd（書く側など）。
# テストを動かす環境から受け継いだ fd は、toboe のパイプではないので、数えない
leaked = sorted(fd for fd, key in fds.items() if fd not in named and key in ours)
with open(rec, "a") as f:
    f.write("args:" + " ".join(args) + "\n")
    f.write("named:" + " ".join(map(str, named)) + "\n")
    f.write("leaked:" + " ".join(map(str, leaked)) + "\n")
    f.write("before:" + " ".join(sorted(os.listdir(out))) + "\n")
for fd in fds:
    if fd not in named:
        os.close(fd)
st = subprocess.run(["openssl"] + args, pass_fds=named).returncode
with open(rec, "a") as f:
    f.write("after:" + " ".join(sorted(os.listdir(out))) + "\n")
sys.exit(st)
"#,
                rec = record.display().to_string(),
                out = out_dir.display().to_string()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        (script, record)
    }

    fn export_recorded(pbe: Pbe) -> Option<(String, PathBuf, tempfile::TempDir)> {
        if !have_openssl() {
            eprintln!("skipped: openssl not found");
            return None;
        }
        if Command::new("python3").arg("--version").output().is_err() {
            eprintln!("skipped: python3 not found");
            return None;
        }
        let dir = tempfile::tempdir().unwrap();
        let out_dir = dir.path().join("out");
        std::fs::create_dir(&out_dir).unwrap();
        let (script, record) = recording_openssl(dir.path(), &out_dir);
        let (ca_cert, ca_key) = ca();
        let i = issue("phone", &ca_cert, &ca_key, 30).unwrap();
        let p12 = out_dir.join("phone.p12");
        export_p12_with(
            &script,
            "phone",
            &i.cert_pem,
            &i.key_pem,
            Some(&ca_cert),
            "correct horse",
            pbe,
            &p12,
        )
        .unwrap();
        Some((std::fs::read_to_string(record).unwrap(), p12, dir))
    }

    /// 秘密鍵も証明書も、出力先のディレクトリには一度も置かない。すべてパイプで渡す。
    #[test]
    fn export_never_puts_a_file_in_the_output_directory_while_openssl_runs() {
        let Some((rec, p12, dir)) = export_recorded(Pbe::Legacy) else {
            return;
        };
        assert!(rec.contains("before:\n"), "{rec}");
        assert!(rec.contains("after:\n"), "{rec}");
        let args = rec.lines().find(|l| l.starts_with("args:")).unwrap();
        // 引数に、ディスク上のファイルの名前（一時ファイル）も、パスワードも載らない
        assert!(!args.contains(dir.path().to_str().unwrap()), "{args}");
        assert!(!args.contains("correct horse"), "{args}");
        assert!(args.contains("-in /dev/stdin"), "{args}");
        assert!(args.contains("-inkey /dev/fd/"), "{args}");
        assert!(args.contains("-certfile /dev/fd/"), "{args}");
        assert!(args.contains("-passout fd:"), "{args}");
        assert!(!args.contains("-out"), "{args}");
        assert!(args.contains("-legacy -macalg sha1"), "{args}");
        // toboe のパイプのうち、openssl に渡るのは、0〜2 と、引数に出た読む側だけ（書く側が漏れると、openssl は EOF を受けられない）
        let line = |k: &str| {
            rec.lines()
                .find_map(|l| l.strip_prefix(k))
                .unwrap()
                .to_string()
        };
        assert_eq!(line("leaked:"), "", "{rec}");
        assert_eq!(line("named:").split(' ').count(), 3, "{rec}");
        // 出来上がったのは、出力先の 1 つだけ
        let names: Vec<_> = std::fs::read_dir(p12.parent().unwrap())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, ["phone.p12"]);
        assert_eq!(
            std::fs::metadata(&p12).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    /// `--aes` は、openssl の既定に頼らず、方式を明示する（OpenSSL 1.1 の既定は legacy）。
    #[test]
    fn export_aes_names_every_algorithm_explicitly() {
        let Some((rec, _, _dir)) = export_recorded(Pbe::Aes) else {
            return;
        };
        let args = rec.lines().find(|l| l.starts_with("args:")).unwrap();
        assert!(
            args.contains("-keypbe AES-256-CBC -certpbe AES-256-CBC -macalg sha256"),
            "{args}"
        );
        assert!(!args.contains("-legacy"), "{args}");
    }

    /// openssl が失敗しても、出力先には何も残らない。
    #[test]
    fn a_failing_openssl_leaves_nothing_in_the_output_directory() {
        let dir = tempfile::tempdir().unwrap();
        let out_dir = dir.path().join("out");
        std::fs::create_dir(&out_dir).unwrap();
        let script = dir.path().join("openssl");
        std::fs::write(
            &script,
            "#!/bin/sh\necho 'boom correct horse' >&2\nexit 1\n",
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let (ca_cert, ca_key) = ca();
        let i = issue("phone", &ca_cert, &ca_key, 30).unwrap();
        let err = export_p12_with(
            &script,
            "phone",
            &i.cert_pem,
            &i.key_pem,
            None,
            "correct horse",
            Pbe::Legacy,
            &out_dir.join("phone.p12"),
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("boom [redacted]"), "{err}");
        assert_eq!(std::fs::read_dir(&out_dir).unwrap().count(), 0);
    }

    /// 出力先が既にあれば、書き切った一時ファイルがあっても、上書きしない。一時的な名前も残さない。
    #[test]
    fn the_final_write_never_overwrites_and_leaves_no_temporary_file() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("phone.p12");
        std::fs::write(&p, b"theirs").unwrap();
        let e = write_new_file(&p, b"ours", 0o600).unwrap_err();
        assert!(e.to_string().contains("exists"), "{e}");
        assert_eq!(std::fs::read(&p).unwrap(), b"theirs");
        let names = |d: &Path| -> Vec<_> {
            std::fs::read_dir(d)
                .unwrap()
                .map(|e| e.unwrap().file_name().into_string().unwrap())
                .collect()
        };
        assert_eq!(names(dir.path()), ["phone.p12"]);

        let q = dir.path().join("new.p12");
        write_new_file(&q, b"ours", 0o600).unwrap();
        assert_eq!(std::fs::read(&q).unwrap(), b"ours");
        assert_eq!(
            std::fs::metadata(&q).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let mut n = names(dir.path());
        n.sort();
        assert_eq!(n, ["new.p12", "phone.p12"]);
    }

    /// 出力先の名前が長くても（ファイル名の上限に近くても）、一時的な名前で失敗しない。
    #[test]
    fn a_long_output_name_still_fits_the_temporary_name() {
        let dir = tempfile::tempdir().unwrap();
        let q = dir.path().join(format!("{}.p12", "n".repeat(250)));
        write_new_file(&q, b"ours", 0o600).unwrap();
        assert_eq!(std::fs::read(&q).unwrap(), b"ours");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    /// hard link を使えないファイルシステムでは、直接書く（このときも上書きしない）。
    #[test]
    fn without_hard_links_the_file_is_written_directly() {
        let dir = tempfile::tempdir().unwrap();
        let unsupported =
            |_: &Path, _: &Path| Err(std::io::Error::from(std::io::ErrorKind::Unsupported));
        let q = dir.path().join("usb.p12");
        write_new_atomically(&q, b"ours", 0o600, unsupported).unwrap();
        assert_eq!(std::fs::read(&q).unwrap(), b"ours");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
        let e = write_new_atomically(&q, b"again", 0o600, unsupported).unwrap_err();
        assert!(e.to_string().contains("exists"), "{e}");
        assert_eq!(std::fs::read(&q).unwrap(), b"ours");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn a_password_file_readable_by_others_is_warned_about() {
        let p = Path::new("/x/pw");
        assert!(password_file_warning(p, 0o100600).is_none());
        assert!(password_file_warning(p, 0o100400).is_none());
        let w = password_file_warning(p, 0o100644).unwrap();
        assert!(w.contains("/x/pw") && w.contains("644"), "{w}");
        assert!(password_file_warning(p, 0o100640).is_some());
        assert!(password_file_warning(p, 0o100604).is_some());
    }
}
