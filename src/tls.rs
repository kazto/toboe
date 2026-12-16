//! mTLS（相互 TLS）によるクライアント認証（設計 5.2）。
//!
//! - クライアント証明書を必須にし、自前の CA で署名されたものだけを受け付ける
//!   （`WebPkiClientVerifier`）
//! - さらに、公開鍵（SPKI）の SHA-256 が許可リストにあるものだけを、**ハンドシェイクの途中で**
//!   受け付ける（`SpkiVerifier`）。許可リストにない端末は、HTTP に到達する前に拒否される
//! - 端末名は許可リストから引き、リクエストの拡張（`Extension<ClientIdentity>`）に入れる
//! - 許可リストを差し替えると（[`AllowListHandle::reload`]）、外れた端末の接続は切断される
//!   （SSE のような長い接続も含む）
//! - トークン認証や、URL のクエリ文字列による認証は持たない

use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use hyper::Request;
use hyper::body::Incoming;
use hyper::service::service_fn;
use hyper_util::rt::{TokioExecutor, TokioIo};
use hyper_util::server::conn::auto::Builder;
use rustls::client::danger::HandshakeSignatureValid;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, UnixTime};
use rustls::server::WebPkiClientVerifier;
use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use rustls::{
    CertificateError, DigitallySignedStruct, DistinguishedName, RootCertStore, ServerConfig,
    SignatureScheme,
};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;
use tokio_rustls::TlsAcceptor;
use tower::ServiceExt;

use crate::auth::{AllowList, ClientIdentity, SharedAllowList, spki_sha256};
use crate::config::Client;

/// TLS のハンドシェイクを待つ時間。
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, thiserror::Error)]
pub enum TlsError {
    #[error("cannot read {path}: {reason}")]
    Read { path: PathBuf, reason: String },
    #[error("{0}: no certificate found")]
    NoCertificates(PathBuf),
    #[error("cannot build the client verifier: {0}")]
    Verifier(String),
    #[error(transparent)]
    Rustls(#[from] rustls::Error),
}

/// CA の検証に加えて、SPKI の SHA-256 を許可リストと照合する。
#[derive(Debug)]
struct SpkiVerifier {
    inner: Arc<dyn ClientCertVerifier>,
    allow: SharedAllowList,
}

impl ClientCertVerifier for SpkiVerifier {
    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        self.inner.root_hint_subjects()
    }

    fn verify_client_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        now: UnixTime,
    ) -> Result<ClientCertVerified, rustls::Error> {
        // まず CA の署名・有効期限などを確認する
        let verified = self
            .inner
            .verify_client_cert(end_entity, intermediates, now)?;
        let spki = spki_sha256(end_entity)
            .map_err(|_| rustls::Error::InvalidCertificate(CertificateError::BadEncoding))?;
        if !self.allow.load().contains(&spki) {
            // 指紋は秘密ではない。許可リストに追加したい運用者が、ログから値を取れるようにする
            tracing::warn!(spki = %spki, "rejected a client certificate: not in the allow list");
            return Err(rustls::Error::InvalidCertificate(
                CertificateError::ApplicationVerificationFailure,
            ));
        }
        Ok(verified)
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        self.inner.verify_tls12_signature(message, cert, dss)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        self.inner.verify_tls13_signature(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.inner.supported_verify_schemes()
    }

    fn offer_client_auth(&self) -> bool {
        true
    }

    fn client_auth_mandatory(&self) -> bool {
        true
    }
}

fn read_certs(path: &Path) -> Result<Vec<CertificateDer<'static>>, TlsError> {
    let read_err = |e: rustls::pki_types::pem::Error| TlsError::Read {
        path: path.to_path_buf(),
        reason: e.to_string(),
    };
    let certs = CertificateDer::pem_file_iter(path)
        .map_err(read_err)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(read_err)?;
    if certs.is_empty() {
        return Err(TlsError::NoCertificates(path.to_path_buf()));
    }
    Ok(certs)
}

/// サーバ証明書・鍵・クライアント用の CA から、`ServerConfig` を作る。
pub fn server_config(
    tls_cert: &Path,
    tls_key: &Path,
    client_ca: &Path,
    allow: SharedAllowList,
) -> Result<Arc<ServerConfig>, TlsError> {
    // ring の provider は、ポスト量子の鍵交換に対応しないため非推奨になっている。通信は tailnet
    // （WireGuard）の内側なので、C のビルド環境を要する aws-lc-rs ではなく ring を使う。
    // 方針を変えるときは、`rustls` の feature を `aws-lc-rs` に替え、ここを差し替える。
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());

    let certs = read_certs(tls_cert)?;
    let key = PrivateKeyDer::from_pem_file(tls_key).map_err(|e| TlsError::Read {
        path: tls_key.to_path_buf(),
        reason: e.to_string(),
    })?;

    let mut roots = RootCertStore::empty();
    for ca in read_certs(client_ca)? {
        roots.add(ca)?;
    }
    let inner = WebPkiClientVerifier::builder_with_provider(Arc::new(roots), Arc::clone(&provider))
        .build()
        .map_err(|e| TlsError::Verifier(e.to_string()))?;

    let verifier = SpkiVerifier { inner, allow };
    let mut config = ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()?
        .with_client_cert_verifier(Arc::new(verifier))
        .with_single_cert(certs, key)?;
    config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    Ok(Arc::new(config))
}

/// 許可リストの差し替え口。差し替えると、外れた端末の接続が切断される。
#[derive(Clone)]
pub struct AllowListHandle {
    allow: SharedAllowList,
    generation: Arc<watch::Sender<u64>>,
}

impl AllowListHandle {
    pub fn new(allow: SharedAllowList) -> Self {
        Self {
            allow,
            generation: Arc::new(watch::channel(0).0),
        }
    }

    pub fn allow_list(&self) -> &SharedAllowList {
        &self.allow
    }

    /// 許可リストを差し替える。新しい接続には新しいリストが使われ、開いている接続のうち、
    /// 外れた端末のものは切断される。
    pub fn reload(&self, clients: &[Client]) {
        self.allow.store(AllowList::from_clients(clients));
        self.generation.send_modify(|g| *g += 1);
    }

    fn subscribe(&self) -> watch::Receiver<u64> {
        self.generation.subscribe()
    }
}

/// mTLS で待ち受ける HTTP サーバ。
pub struct MtlsServer {
    listener: TcpListener,
    acceptor: TlsAcceptor,
    handle: AllowListHandle,
    router: Router,
}

impl MtlsServer {
    pub fn new(
        listener: TcpListener,
        tls: Arc<ServerConfig>,
        handle: AllowListHandle,
        router: Router,
    ) -> Self {
        Self {
            listener,
            acceptor: TlsAcceptor::from(tls),
            handle,
            router,
        }
    }

    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        self.listener.local_addr()
    }

    /// `shutdown` が完了するまで、接続を受け付け続ける。
    pub async fn serve(self, shutdown: impl Future<Output = ()>) {
        tokio::pin!(shutdown);
        loop {
            tokio::select! {
                () = &mut shutdown => break,
                accepted = self.listener.accept() => match accepted {
                    Ok((tcp, _peer)) => {
                        tokio::spawn(handle_connection(
                            tcp,
                            self.acceptor.clone(),
                            self.handle.clone(),
                            self.router.clone(),
                        ));
                    }
                    Err(e) => {
                        tracing::warn!(error = %e, "accept failed");
                        tokio::time::sleep(Duration::from_millis(100)).await;
                    }
                },
            }
        }
    }
}

async fn handle_connection(
    tcp: TcpStream,
    acceptor: TlsAcceptor,
    handle: AllowListHandle,
    router: Router,
) {
    let _ = tcp.set_nodelay(true);
    // 切断を取りこぼさないよう、ハンドシェイクの前に購読する
    let mut generation = handle.subscribe();

    let tls = match tokio::time::timeout(HANDSHAKE_TIMEOUT, acceptor.accept(tcp)).await {
        Ok(Ok(stream)) => stream,
        Ok(Err(e)) => {
            tracing::debug!(error = %e, "TLS handshake failed");
            return;
        }
        Err(_) => {
            tracing::debug!("TLS handshake timed out");
            return;
        }
    };

    // 端末名は、許可リストから引く（証明書の CN は使わない）
    let identity = tls
        .get_ref()
        .1
        .peer_certificates()
        .and_then(|chain| chain.first())
        .and_then(|cert| spki_sha256(cert).ok())
        .and_then(|spki| handle.allow.load().identify(&spki));
    let Some(identity) = identity else {
        // ハンドシェイクの検証を通っているので、通常は起こらない（直後に差し替えられた場合など）
        tracing::warn!("closing a connection without a known client identity");
        return;
    };
    tracing::info!(client = %identity.name, "client connected");

    let service = {
        let identity = identity.clone();
        service_fn(move |req: Request<Incoming>| {
            let mut req = req.map(Body::new);
            req.extensions_mut().insert(identity.clone());
            router.clone().oneshot(req)
        })
    };
    let builder = Builder::new(TokioExecutor::new());
    let conn = builder.serve_connection_with_upgrades(TokioIo::new(tls), service);
    tokio::pin!(conn);

    tokio::select! {
        result = &mut conn => {
            if let Err(e) = result {
                tracing::debug!(client = %identity.name, error = %e, "connection ended with an error");
            }
        }
        () = removed(&mut generation, &handle.allow, &identity) => {
            tracing::info!(
                client = %identity.name,
                "closing the connection: the client was removed from the allow list, or its permissions changed"
            );
        }
    }
}

/// 許可リストから外れたら完了する。
async fn removed(rx: &mut watch::Receiver<u64>, allow: &SharedAllowList, who: &ClientIdentity) {
    loop {
        // 購読してから確認までの間の差し替えを取りこぼさないよう、先に確認する
        if !allow.load().is_current(who) {
            return;
        }
        if rx.changed().await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}
