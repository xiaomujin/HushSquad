//! 控制面：TLS 1.3 连接、证书信任、语音密钥导出。
//!
//! 只做三件事：把 `TcpStream` 变成 `TlsStream`、按信任策略校验证书、从导出器里取那 64 字节。
//! 握手状态机在 `client-core`，不在这里。
//!
//! # 三种信任策略
//!
//! | 策略 | 什么时候用 | 安全性 |
//! |---|---|---|
//! | TOFU（默认） | 一般情况 | 第一次连信任并记住指纹，之后变了就拒绝 |
//! | `--ca <pem>` | 有明确要信任的证书 | 只认这一张，指纹无关 |
//! | `--insecure` | 本机调试 | 不校验，中间人可冒充 |
//!
//! TOFU 与 SSH 的 `known_hosts` 是同一个模型：**首次使用即信任，之后固定**。
//! 它换掉了「先把 cert.pem 拷到每台机器」这一步 —— 那正是用户抱怨的「操作过于复杂」。
//! 代价是第一次连接没有保护（这正是 TOFU 的定义），所以服务器启动时会把指纹打印出来，
//! 需要认真核对时可以对一眼。

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use store::client::{ClientStore, fingerprint_of, format_fingerprint};
use tokio::net::{TcpStream, lookup_host};

use crate::Cancellation;
use tokio_rustls::TlsConnector;
use tokio_rustls::client::TlsStream;
use tokio_rustls::rustls;
use tokio_rustls::rustls::client::danger::{
    HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier,
};
use tokio_rustls::rustls::crypto::CryptoProvider;
use tokio_rustls::rustls::pki_types::pem::PemObject;
use tokio_rustls::rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use tokio_rustls::rustls::{DigitallySignedStruct, Error, SignatureScheme};

pub(crate) const DNS_TIMEOUT: Duration = Duration::from_secs(5);
const TCP_TIMEOUT: Duration = Duration::from_secs(5);
const TLS_TIMEOUT: Duration = Duration::from_secs(10);

/// ALPN 协议名（协议草案 §0），必须与服务器一致。
pub const ALPN: &[u8] = b"hushsquad/1";

/// 信任策略。
#[derive(Clone)]
pub enum Trust {
    /// 首次使用即信任，之后固定指纹。
    Tofu {
        /// 本地库（存指纹）。
        store: Arc<Mutex<ClientStore>>,
        /// 按哪个主机名记（含端口，一台机器多个端口就是多条记录）。
        host: String,
    },
    /// 只信这张证书。
    Ca(PathBuf),
    /// 不校验。
    Insecure,
}

impl core::fmt::Debug for Trust {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Tofu { host, .. } => write!(f, "Tofu({host})"),
            Self::Ca(path) => write!(f, "Ca({})", path.display()),
            Self::Insecure => f.write_str("Insecure"),
        }
    }
}

fn provider() -> Result<Arc<CryptoProvider>, String> {
    CryptoProvider::get_default()
        .cloned()
        .ok_or_else(|| "rustls 没有安装默认加密后端".to_owned())
}

/// 建客户端 TLS 配置。
pub fn client_config(trust: &Trust) -> Result<Arc<rustls::ClientConfig>, String> {
    let builder = rustls::ClientConfig::builder();
    let mut config = match trust {
        Trust::Insecure => builder
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(AcceptAny {
                provider: provider()?,
            }))
            .with_no_client_auth(),
        Trust::Tofu { store, host } => builder
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(Tofu {
                provider: provider()?,
                store: Arc::clone(store),
                host: host.clone(),
            }))
            .with_no_client_auth(),
        Trust::Ca(path) => {
            let mut roots = rustls::RootCertStore::empty();
            let mut added = 0_usize;
            for cert in CertificateDer::pem_file_iter(path)
                .map_err(|e| format!("读证书 {} 失败：{e}", path.display()))?
            {
                let cert = cert.map_err(|e| format!("解析证书 {} 失败：{e}", path.display()))?;
                roots
                    .add(cert)
                    .map_err(|e| format!("证书 {} 不可用：{e}", path.display()))?;
                added += 1;
            }
            if added == 0 {
                return Err(format!("{} 里没有证书", path.display()));
            }
            builder.with_root_certificates(roots).with_no_client_auth()
        }
    };
    config.alpn_protocols = vec![ALPN.to_vec()];
    Ok(Arc::new(config))
}

/// 连接时检测到的证书指纹变化。
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct CertificateChange {
    /// 记录信任使用的服务器地址。
    pub addr: String,
    /// 上次信任的指纹。
    pub known: [u8; 32],
    /// 此次握手看到的指纹。
    pub observed: [u8; 32],
}

impl std::fmt::Display for CertificateChange {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "证书指纹变了：上次是 {}，这次是 {}。",
            format_fingerprint(&self.known),
            format_fingerprint(&self.observed)
        )
    }
}

impl std::error::Error for CertificateChange {}

pub(crate) enum ConnectError {
    CertificateChanged(CertificateChange),
    Other(String),
}

impl From<String> for ConnectError {
    fn from(error: String) -> Self {
        Self::Other(error)
    }
}

impl std::fmt::Display for ConnectError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::CertificateChanged(change) => write!(
                f,
                "{change}\n服务器换了证书？确认是你要的那台之后，用 --reset-trust 重连一次。"
            ),
            Self::Other(error) => f.write_str(error),
        }
    }
}

/// 连上控制面并完成 TLS 握手。
///
/// 第二个返回值是**实际连上的对端地址**。语音面地址在协议里可以是空串，
/// 意思是「沿用你连控制面用的那个地址」；而域名可能解析到多台机器，
/// 重新解析未必还是这一台（那台的会话表里没有我们，语音就通不了），
/// 所以这里把握手用的地址带出去，让调用方直接复用。
pub async fn connect(
    addr: &str,
    trust: &Trust,
    server_name: &str,
) -> Result<(TlsStream<TcpStream>, std::net::SocketAddr), String> {
    connect_cancellable(addr, trust, server_name, &Cancellation::default())
        .await
        .map_err(|error| error.to_string())
}

pub(crate) async fn connect_cancellable(
    addr: &str,
    trust: &Trust,
    server_name: &str,
    cancellation: &Cancellation,
) -> Result<(TlsStream<TcpStream>, std::net::SocketAddr), ConnectError> {
    let config = client_config(trust)?;
    let addresses: Vec<_> = tokio::time::timeout(DNS_TIMEOUT, lookup_host(addr))
        .await
        .map_err(|_| format!("解析服务器地址超时：{addr}"))?
        .map_err(|e| format!("解析服务器地址 {addr} 失败：{e}"))?
        .collect();
    let tcp = tokio::time::timeout(TCP_TIMEOUT, TcpStream::connect(addresses.as_slice()))
        .await
        .map_err(|_| format!("TCP 连接超时：{addr}"))?
        .map_err(|e| format!("连不上 {addr}：{e}"))?;
    let peer = tcp
        .peer_addr()
        .map_err(|e| format!("连上了 {addr}，但取不到对端地址：{e}"))?;
    // 控制面全是小消息（心跳、成员变化），Nagle 只会白加 40 ms。
    tcp.set_nodelay(true).ok();
    let name = ServerName::try_from(server_name.to_owned())
        .map_err(|e| format!("证书名 {server_name:?} 不合法：{e}"))?;
    let stream = tokio::time::timeout(TLS_TIMEOUT, TlsConnector::from(config).connect(name, tcp))
        .await
        .map_err(|_| format!("TLS 握手超时：{addr}"))?
        .map_err(|error| {
            if let Some(Error::Other(other)) = error
                .get_ref()
                .and_then(|source| source.downcast_ref::<Error>())
                && let Some(change) = other.0.downcast_ref::<CertificateChange>()
            {
                return ConnectError::CertificateChanged(change.clone());
            }
            ConnectError::Other(format!("TLS 握手失败：{error}"))
        })?;
    if let Trust::Tofu { store, host } = trust {
        let certificate = stream
            .get_ref()
            .1
            .peer_certificates()
            .and_then(|certificates| certificates.first())
            .ok_or_else(|| "TLS 握手未提供服务器证书".to_owned())?;
        let fingerprint = fingerprint_of(certificate.as_ref());
        let pinned = cancellation.while_active(|| {
            store
                .lock()
                .map_err(|_| "本地库的锁中毒了".to_owned())?
                .pin_or_get(host, &fingerprint)
                .map_err(|error| format!("保存服务器指纹失败：{error}"))
        })?;
        if pinned != fingerprint {
            return Err(ConnectError::CertificateChanged(CertificateChange {
                addr: host.clone(),
                known: pinned,
                observed: fingerprint,
            }));
        }
    }
    Ok((stream, peer))
}

/// 从 TLS 导出器取 64 字节，供 HKDF 派生语音密钥。
///
/// 上下文是 `session_id || voice_token`（协议草案 §3）：两端都能独立算出，
/// 所以不需要在控制面里传密钥，密钥也就不会出现在日志里。
pub fn exporter(
    tls: &TlsStream<TcpStream>,
    session_id: u64,
    voice_token: &[u8; 16],
) -> Result<[u8; transport::EXPORTER_LEN], String> {
    let context = transport::exporter_context(session_id, voice_token);
    // 注意：`export_keying_material` 是**按值**吃缓冲区、再把它填好的副本返回的。
    // 写成 `...?; Ok(buf)` 会拿回 64 个零 —— 编译能过、类型也对，直到 BindAck 解不开才发现。
    let out = tls
        .get_ref()
        .1
        .export_keying_material(
            [0u8; transport::EXPORTER_LEN],
            transport::EXPORTER_LABEL,
            Some(&context),
        )
        .map_err(|e| format!("TLS 导出器失败：{e}"))?;
    Ok(out)
}

/// TOFU 校验器：第一次记住指纹，之后必须一致。
///
/// 它**不**验证书链（自签证书本来就没有链），但**会**验证握手的签名确实由这张证书的
/// 私钥签出 —— 那一步由 `verify_tls13_signature` 委托给 rustls 完成，所以「对面持有私钥」
/// 这件事仍然成立。TOFU 补的是另一半：**这张证书是不是我上次见的那个**。
#[derive(Debug)]
struct Tofu {
    provider: Arc<CryptoProvider>,
    store: Arc<Mutex<ClientStore>>,
    host: String,
}

impl ServerCertVerifier for Tofu {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, Error> {
        let fingerprint = fingerprint_of(end_entity.as_ref());
        let store = self
            .store
            .lock()
            .map_err(|_| Error::General("本地库的锁中毒了".to_owned()))?;
        match store
            .fingerprint(&self.host)
            .map_err(|e| Error::General(e.to_string()))?
        {
            Some(known) if known != fingerprint => Err(Error::Other(rustls::OtherError(Arc::new(
                CertificateChange {
                    addr: self.host.clone(),
                    known,
                    observed: fingerprint,
                },
            )))),
            _ => Ok(ServerCertVerified::assertion()),
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

/// `--insecure` 用的校验器：只做签名自洽性检查，不看证书链与名字。
#[derive(Debug)]
struct AcceptAny {
    provider: Arc<CryptoProvider>,
}

impl ServerCertVerifier for AcceptAny {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn alpn_is_the_one_in_the_spec() {
        assert_eq!(ALPN, b"hushsquad/1");
    }

    #[test]
    fn every_trust_mode_builds_a_config() {
        let store = Arc::new(Mutex::new(ClientStore::open_memory().expect("内存库")));
        assert!(
            client_config(&Trust::Tofu {
                store: Arc::clone(&store),
                host: "a:1".to_owned()
            })
            .is_ok()
        );
        assert!(client_config(&Trust::Insecure).is_ok());
    }

    #[test]
    fn observing_a_first_certificate_does_not_pin_it_during_validation() {
        let store = Arc::new(Mutex::new(ClientStore::open_memory().expect("内存库")));
        let host = "example.test:64738";
        // 先构造默认配置，让 rustls 和正常连接一样选择加密后端。
        let _ = rustls::ClientConfig::builder();
        let verifier = Tofu {
            provider: provider().expect("加密后端"),
            store: Arc::clone(&store),
            host: host.to_owned(),
        };
        let cert = CertificateDer::from(&[1, 2, 3][..]);
        let name = ServerName::try_from("example.test").expect("服务器名字");
        verifier
            .verify_server_cert(&cert, &[], &name, &[], UnixTime::now())
            .expect("首次证书允许继续验证签名");
        assert_eq!(store.lock().unwrap().fingerprint(host).unwrap(), None);
    }

    #[test]
    fn a_missing_ca_file_is_reported_with_the_path() {
        let err = client_config(&Trust::Ca(PathBuf::from("definitely-not-here.pem"))).unwrap_err();
        assert!(
            err.contains("definitely-not-here.pem"),
            "报错要带路径：{err}"
        );
    }
}
