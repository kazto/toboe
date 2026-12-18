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

fn invalid(s: impl Into<String>) -> CertError {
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
fn checked(text: String) -> Result<String, CertError> {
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
            "a subcommand is required (issue, fingerprint, revoke, export)",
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

fn read_password_file(path: &Path) -> Result<String, CertError> {
    let text = std::fs::read_to_string(path).map_err(|source| CertError::Read {
        path: path.to_path_buf(),
        source,
    })?;
    normalize_password(&text)
}

fn read_password_stdin() -> Result<String, CertError> {
    let mut text = String::new();
    std::io::stdin()
        .read_line(&mut text)
        .map_err(|e| invalid(format!("cannot read the password from standard input: {e}")))?;
    normalize_password(&text)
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
    if unsafe { libc::tcsetattr(fd, libc::TCSAFLUSH, &term) } != 0 {
        return Err(invalid("cannot hide the password input"));
    }
    let mut line = String::new();
    let read = std::io::stdin().read_line(&mut line);
    let restored = unsafe { libc::tcsetattr(fd, libc::TCSAFLUSH, &saved) };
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

    let dir = out_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let tmp = dir.join(format!(
        ".{}.p12.tmp{}",
        out_path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("export"),
        std::process::id()
    ));
    let _ = std::fs::remove_file(&tmp);

    // 入力の PEM は、一時ファイルに 0600 で置く。openssl の引数にはパスワードを載せない
    let cert_tmp = dir.join(format!(".toboe-cert-{}.pem", std::process::id()));
    let key_tmp = dir.join(format!(".toboe-key-{}.pem", std::process::id()));
    let ca_tmp = dir.join(format!(".toboe-ca-{}.pem", std::process::id()));
    let _ = std::fs::remove_file(&cert_tmp);
    let _ = std::fs::remove_file(&key_tmp);
    let _ = std::fs::remove_file(&ca_tmp);
    let cleanup = || {
        let _ = std::fs::remove_file(&tmp);
        let _ = std::fs::remove_file(&cert_tmp);
        let _ = std::fs::remove_file(&key_tmp);
        let _ = std::fs::remove_file(&ca_tmp);
    };
    if let Err(e) = write_new_bytes(&cert_tmp, cert_pem.as_bytes(), 0o600) {
        cleanup();
        return Err(e);
    }
    if let Err(e) = write_new_bytes(&key_tmp, key_pem.as_bytes(), 0o600) {
        cleanup();
        return Err(e);
    }
    if let Some(ca) = ca_pem
        && let Err(e) = write_new_bytes(&ca_tmp, ca.as_bytes(), 0o600)
    {
        cleanup();
        return Err(e);
    }

    let mut cmd = Command::new("openssl");
    cmd.args(["pkcs12", "-export", "-inkey"])
        .arg(&key_tmp)
        .arg("-in")
        .arg(&cert_tmp)
        .arg("-out")
        .arg(&tmp)
        .args(["-name", name, "-passout", "stdin"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    if ca_pem.is_some() {
        cmd.arg("-certfile").arg(&ca_tmp);
    }
    if pbe == Pbe::Legacy {
        cmd.args(["-legacy", "-macalg", "sha1"]);
    }
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            cleanup();
            return Err(CertError::Cert(format!(
                "cannot run openssl (needed to write PKCS#12): {e}"
            )));
        }
    };
    if let Some(mut stdin) = child.stdin.take() {
        let wrote = stdin
            .write_all(password.as_bytes())
            .and_then(|_| stdin.write_all(b"\n"));
        drop(stdin);
        if let Err(e) = wrote {
            let _ = child.kill();
            let _ = child.wait();
            cleanup();
            return Err(CertError::Cert(format!(
                "cannot pass the password to openssl: {e}"
            )));
        }
    }
    let output = match child.wait_with_output() {
        Ok(o) => o,
        Err(e) => {
            cleanup();
            return Err(CertError::Cert(format!("openssl pkcs12 failed: {e}")));
        }
    };
    if !output.status.success() {
        cleanup();
        let err = String::from_utf8_lossy(&output.stderr);
        let err = err.replace(&password, "[redacted]");
        return Err(CertError::Cert(format!(
            "openssl pkcs12 failed: {}",
            err.trim()
        )));
    }
    let bytes = match std::fs::read(&tmp) {
        Ok(b) => b,
        Err(e) => {
            cleanup();
            return Err(CertError::Read {
                path: tmp.clone(),
                source: e,
            });
        }
    };
    cleanup();
    write_new_bytes(out_path, &bytes, 0o600)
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
