//! 証明書の発行と、許可リストの編集（`toboe cert ...`。設計 5.2）。
//!
//! - `issue`: CA で、端末のクライアント証明書を署名する。端末の秘密鍵は、ここで作り、ファイルに書く（0600）。
//!   CA の秘密鍵は、読むだけで、どこにも書かない
//! - `fingerprint`: 証明書の公開鍵（SPKI）の SHA-256。許可リストに書く値
//! - 設定ファイルの編集は、コメントや書式を保ち、書く前に、設定として正しいか確かめる

use std::io::Write;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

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
    f.write_all(contents.as_bytes()).map_err(werr)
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
            "a subcommand is required (issue, fingerprint, revoke)",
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
        other => Err(invalid(format!("unknown subcommand: {other}"))),
    }
}
