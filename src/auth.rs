//! クライアントの認証情報：SPKI の計算と、許可リスト（設計 5.2）。
//!
//! - 端末は、クライアント証明書の**公開鍵（SPKI）の SHA-256** で識別する。証明書全体ではなく
//!   公開鍵なので、同じ鍵で証明書を更新しても許可リストを変えなくてよい
//! - 端末名は**許可リスト（設定ファイルの `[[clients]] name`）から引く**。証明書の CN は使わない
//!   （CA の鍵が漏れた場合に、CN は自由に名乗れるため）

use std::collections::HashMap;
use std::fmt;
use std::sync::Arc;

use arc_swap::ArcSwap;
use sha2::{Digest, Sha256};

use crate::config::{
    Role, {Client, Spki},
};

#[derive(Debug, thiserror::Error)]
#[error("cannot parse the client certificate: {0}")]
pub struct CertParseError(String);

/// 証明書（DER）から、公開鍵（SPKI）の SHA-256 を計算する。
pub fn spki_sha256(cert_der: &[u8]) -> Result<Spki, CertParseError> {
    let (_, cert) =
        x509_parser::parse_x509_certificate(cert_der).map_err(|e| CertParseError(e.to_string()))?;
    let digest = Sha256::digest(cert.tbs_certificate.subject_pki.raw);
    Ok(Spki(digest.into()))
}

/// 認証済みの端末。リクエストの拡張（`Extension<ClientIdentity>`）に入る。
#[derive(Clone, Debug)]
pub struct ClientIdentity {
    /// 許可リストの名前（監査ログの「誰が」）。証明書の CN ではない。
    pub name: Arc<str>,
    pub spki: Spki,
    pub perms: Permissions,
}

/// 端末の権限（`[[clients]]` の `role`、`allow_keys`、`profiles`）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Permissions {
    pub role: Role,
    pub allow_keys: bool,
    /// `None` は、すべてのプロファイル。
    pub profiles: Option<Arc<[String]>>,
}

impl Permissions {
    pub fn of(c: &Client) -> Self {
        Self {
            role: c.role,
            allow_keys: c.allow_keys,
            profiles: c.profiles.as_ref().map(|l| l.as_slice().into()),
        }
    }

    pub fn may_use_profile(&self, name: &str) -> bool {
        self.profiles
            .as_ref()
            .is_none_or(|l| l.iter().any(|p| p == name))
    }
}

/// 許可する端末の一覧。
#[derive(Debug, Default)]
pub struct AllowList {
    by_spki: HashMap<Spki, (Arc<str>, Permissions)>,
}

impl AllowList {
    pub fn from_clients(clients: &[Client]) -> Self {
        Self {
            by_spki: clients
                .iter()
                .map(|c| {
                    (
                        c.spki_sha256,
                        (Arc::from(c.name.as_str()), Permissions::of(c)),
                    )
                })
                .collect(),
        }
    }

    pub fn identify(&self, spki: &Spki) -> Option<ClientIdentity> {
        self.by_spki.get(spki).map(|(name, perms)| ClientIdentity {
            name: Arc::clone(name),
            spki: *spki,
            perms: perms.clone(),
        })
    }

    /// 接続が始まったときの権限のまま、許可リストにあるか。外された、または権限が変わったら、偽。
    pub fn is_current(&self, who: &ClientIdentity) -> bool {
        self.by_spki
            .get(&who.spki)
            .is_some_and(|(name, perms)| *name == who.name && *perms == who.perms)
    }

    pub fn contains(&self, spki: &Spki) -> bool {
        self.by_spki.contains_key(spki)
    }

    pub fn len(&self) -> usize {
        self.by_spki.len()
    }

    pub fn is_empty(&self) -> bool {
        self.by_spki.is_empty()
    }
}

/// 差し替えられる許可リスト。TLS のハンドシェイク（同期）と、接続の監視の両方から読む。
#[derive(Clone)]
pub struct SharedAllowList(Arc<ArcSwap<AllowList>>);

impl SharedAllowList {
    pub fn new(list: AllowList) -> Self {
        Self(Arc::new(ArcSwap::from_pointee(list)))
    }

    pub fn load(&self) -> Arc<AllowList> {
        self.0.load_full()
    }

    pub fn store(&self, list: AllowList) {
        self.0.store(Arc::new(list));
    }
}

impl fmt::Debug for SharedAllowList {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "SharedAllowList({} clients)", self.load().len())
    }
}
