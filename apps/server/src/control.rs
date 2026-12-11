//! TLS 1.3 控制面。一条连接的回复和广播走同一个 FIFO。
//! 服务器在状态锁内按变更顺序入队，连接在锁外写 TLS。

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use protocol::control::proto::{ControlMessage, control_message::Kind};
use protocol::{Framer, encode_frame};
use server_core::{Action, Server, SessionId, SessionState};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc, oneshot};
use tokio::time::{Instant, sleep_until, timeout, timeout_at};
use tokio_rustls::TlsAcceptor;
use tokio_rustls::rustls;
use tokio_rustls::rustls::pki_types::pem::PemObject;
use tokio_rustls::rustls::pki_types::{CertificateDer, PrivateKeyDer};

use crate::control_worker::ControlDispatcher;
use crate::{Shared, now_ms};

/// 单会话普通出站帧的上限，另为最终错误回复保留一个槽位。
const OUTBOX_CAPACITY: usize = 64;
const WRITE_TIMEOUT: Duration = Duration::from_secs(5);
const CLOSE_TIMEOUT: Duration = Duration::from_secs(2);
const TLS_TIMEOUT_ERROR: &str = "TLS 握手超时";
pub(crate) const AUTH_TIMEOUT_ERROR: &str = "应用认证超时";

/// 单个监听器的连接建立限额。
#[derive(Debug, Clone, Copy)]
pub struct HandshakeLimits {
    /// 从接收 TCP 连接到完成应用认证的最大连接数。
    pub max_pending: usize,
    /// 从接收 TCP 连接开始的 TLS 握手期限。
    pub tls_timeout: Duration,
    /// TLS 完成后，收到并处理 ClientHello 和 Auth 的总期限。
    pub auth_timeout: Duration,
}

impl Default for HandshakeLimits {
    fn default() -> Self {
        Self {
            max_pending: 32,
            tls_timeout: Duration::from_secs(5),
            auth_timeout: Duration::from_secs(10),
        }
    }
}

/// 一条控制连接的出站队列与关闭通知。
pub struct Outbox {
    frames: mpsc::Sender<Vec<u8>>,
    close: oneshot::Sender<Close>,
}

struct OutboxReceiver {
    frames: mpsc::Receiver<Vec<u8>>,
    close: oneshot::Receiver<Close>,
}

enum Close {
    DrainUntil(Instant),
    Abort(String),
}

impl Outbox {
    fn new(capacity: usize) -> (Self, OutboxReceiver) {
        let (tx, rx) = mpsc::channel(capacity + 1);
        let (close_tx, close_rx) = oneshot::channel();
        (
            Self {
                frames: tx,
                close: close_tx,
            },
            OutboxReceiver {
                frames: rx,
                close: close_rx,
            },
        )
    }

    fn try_enqueue(&self, message: &ControlMessage) -> Result<(), String> {
        let terminal = match &message.kind {
            Some(Kind::AuthResult(result)) => !result.ok,
            Some(Kind::Error(error)) => error.fatal,
            _ => false,
        };
        if !terminal && self.frames.capacity() <= 1 {
            return Err("控制出站队列已满".to_owned());
        }
        let mut frame = Vec::new();
        encode_frame(message, &mut frame).map_err(|error| format!("控制消息编码失败：{error}"))?;
        self.frames.try_send(frame).map_err(|error| match error {
            mpsc::error::TrySendError::Full(_) => "控制出站队列已满".to_owned(),
            mpsc::error::TrySendError::Closed(_) => "控制出站队列已关闭".to_owned(),
        })
    }

    fn stop(self, close: Close) {
        let _ = self.close.send(close);
    }
}

/// ALPN 协议名（协议草案 §0）。
pub const ALPN: &[u8] = b"hushsquad/1";

/// 读 PEM 并建 TLS 配置。
pub fn load_tls(cert: &Path, key: &Path) -> Result<TlsAcceptor, String> {
    // 直接用 rustls-pki-types 自带的 PEM 解析（`PemObject`）。
    // 不再引 `rustls-pemfile`：它 2025-08 起归档，RUSTSEC-2025-0134 标记为不再维护，
    // 而且它现在本来就是这层代码的薄包装。
    let certs: Vec<CertificateDer<'static>> = CertificateDer::pem_file_iter(cert)
        .map_err(|e| format!("读证书 {} 失败：{e}", cert.display()))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("解析证书 {} 失败：{e}", cert.display()))?;
    if certs.is_empty() {
        return Err(format!("{} 里没有证书", cert.display()));
    }
    let private_key = PrivateKeyDer::from_pem_file(key)
        .map_err(|e| format!("读私钥 {} 失败：{e}", key.display()))?;

    let mut config = rustls::ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(certs, private_key)
        .map_err(|e| format!("TLS 配置失败：{e}"))?;
    config.alpn_protocols = vec![ALPN.to_vec()];
    Ok(TlsAcceptor::from(Arc::new(config)))
}

/// 绑定控制面监听地址，返回 (listener, 实际地址)。
pub async fn bind(addr: &str) -> Result<(TcpListener, std::net::SocketAddr), String> {
    let listener = TcpListener::bind(addr)
        .await
        .map_err(|e| format!("控制面监听 {addr} 失败：{e}"))?;
    let local = listener
        .local_addr()
        .map_err(|e| format!("取控制面本地地址失败：{e}"))?;
    Ok((listener, local))
}

/// 起控制面监听（main 用的便捷版本）。
pub async fn spawn(
    shared: Arc<Shared>,
    acceptor: TlsAcceptor,
    bind: String,
) -> Result<tokio::task::JoinHandle<()>, String> {
    let (listener, _) = self::bind(&bind).await?;
    Ok(serve(listener, shared, acceptor))
}

/// 在已绑定的 listener 上跑 accept 循环。
pub fn serve(
    listener: TcpListener,
    shared: Arc<Shared>,
    acceptor: TlsAcceptor,
) -> tokio::task::JoinHandle<()> {
    serve_with_limits(listener, shared, acceptor, HandshakeLimits::default())
}

/// 使用指定的连接建立限额在已绑定的 listener 上跑 accept 循环。
pub fn serve_with_limits(
    listener: TcpListener,
    shared: Arc<Shared>,
    acceptor: TlsAcceptor,
    limits: HandshakeLimits,
) -> tokio::task::JoinHandle<()> {
    let dispatcher = Arc::new(ControlDispatcher::default());
    let pending = Arc::new(Semaphore::new(limits.max_pending));
    tokio::spawn(async move {
        loop {
            let Ok((stream, peer)) = listener.accept().await else {
                continue;
            };
            // 满额时关闭新连接，既不排队也不创建额外任务。
            let Ok(permit) = Arc::clone(&pending).try_acquire_owned() else {
                continue;
            };
            let tls_deadline = Instant::now() + limits.tls_timeout;
            let shared = Arc::clone(&shared);
            let acceptor = acceptor.clone();
            let dispatcher = Arc::clone(&dispatcher);
            tokio::spawn(async move {
                if let Err(message) = handle(
                    shared,
                    acceptor,
                    stream,
                    dispatcher,
                    permit,
                    tls_deadline,
                    limits.auth_timeout,
                )
                .await
                {
                    eprintln!("控制面连接 {peer} 结束：{message}");
                }
            });
        }
    })
}

async fn handle(
    shared: Arc<Shared>,
    acceptor: TlsAcceptor,
    stream: TcpStream,
    dispatcher: Arc<ControlDispatcher>,
    permit: OwnedSemaphorePermit,
    tls_deadline: Instant,
    auth_timeout: Duration,
) -> Result<(), String> {
    stream.set_nodelay(true).ok();
    let tls = timeout_at(tls_deadline, acceptor.accept(stream))
        .await
        .map_err(|_| TLS_TIMEOUT_ERROR.to_owned())?
        .map_err(|e| format!("TLS 握手失败：{e}"))?;
    let tls_finished = Instant::now();
    if tls_finished >= tls_deadline {
        return Err(TLS_TIMEOUT_ERROR.to_owned());
    }
    let auth_deadline = tls_finished + auth_timeout;

    // ---- 分配身份：voice_token 必须是 16 字节随机量（它是未认证源地址唯一的凭证）----
    let mut voice_token = [0u8; protocol::VOICE_TOKEN_LEN];
    getrandom::fill(&mut voice_token).map_err(|e| format!("取随机数失败：{e}"))?;
    let (outbox, receiver) = Outbox::new(OUTBOX_CAPACITY);
    let session_id = {
        let mut server = shared.server.lock().expect("锁没中毒");
        let session_id = server
            .open_session("", voice_token, now_ms())
            .ok_or("服务器已满（max_sessions）")?;
        let context = transport::exporter_context(session_id, &voice_token);
        let exporter = tls.get_ref().1.export_keying_material(
            [0; transport::EXPORTER_LEN],
            transport::EXPORTER_LABEL,
            Some(&context),
        );
        let exporter = match exporter {
            Ok(exporter) => exporter,
            Err(error) => {
                server.close_session(session_id);
                enqueue_actions(&shared, &mut server, Vec::new());
                return Err(format!("TLS 导出器失败：{error}"));
            }
        };
        server.install_keys(session_id, &exporter);
        shared
            .outbox
            .lock()
            .expect("锁没中毒")
            .insert(session_id, outbox);
        session_id
    };
    shared
        .connections
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);

    let (reader, writer) = tokio::io::split(tls);
    let (incoming, frames) = mpsc::channel(OUTBOX_CAPACITY);
    let writes = write_outbox(writer, receiver, WRITE_TIMEOUT);
    tokio::pin!(writes);
    let result = tokio::select! {
        biased;
        result = &mut writes => result,
        result = wait_for_auth_deadline(&shared, session_id, auth_deadline) => result,
        result = read_control(reader, incoming) => result,
        result = dispatch_frames(frames, &shared, session_id, &dispatcher, permit, auth_deadline) => match result {
            Ok(()) => writes.await,
            Err(error) => Err(error),
        },
    };

    let mut server = shared.server.lock().expect("锁没中毒");
    server.close_session(session_id);
    enqueue_actions(&shared, &mut server, Vec::new());
    result
}

async fn read_control(
    mut reader: impl AsyncRead + Unpin,
    incoming: mpsc::Sender<ControlMessage>,
) -> Result<(), String> {
    let mut framer = Framer::new();
    let mut buf = vec![0u8; 8 * 1024];
    loop {
        let n = reader
            .read(&mut buf)
            .await
            .map_err(|error| format!("读失败：{error}"))?;
        if n == 0 {
            return Ok(());
        }
        let mut chunk = &buf[..n];
        while let Some(frame) = framer
            .consume(&mut chunk)
            .map_err(|error| format!("分帧失败：{error}"))?
        {
            incoming
                .try_send(frame)
                .map_err(|_| "控制请求队列已满或关闭".to_owned())?;
        }
    }
}

fn session_ready(shared: &Shared, session_id: SessionId) -> bool {
    shared
        .server
        .lock()
        .expect("锁没中毒")
        .session(session_id)
        .is_some_and(|session| session.state == SessionState::Ready)
}

async fn wait_for_auth_deadline(
    shared: &Shared,
    session_id: SessionId,
    deadline: Instant,
) -> Result<(), String> {
    sleep_until(deadline).await;
    // 工作线程在相同状态锁下检查期限并提交；已就绪的连接不再受握手期限限制。
    if session_ready(shared, session_id) {
        std::future::pending().await
    } else {
        Err(AUTH_TIMEOUT_ERROR.to_owned())
    }
}

async fn dispatch_frames(
    mut incoming: mpsc::Receiver<ControlMessage>,
    shared: &Arc<Shared>,
    session_id: SessionId,
    dispatcher: &ControlDispatcher,
    permit: OwnedSemaphorePermit,
    auth_deadline: Instant,
) -> Result<(), String> {
    let mut pending = Some(permit);
    while let Some(frame) = incoming.recv().await {
        let deadline = pending.as_ref().map(|_| auth_deadline);
        dispatcher
            .dispatch(shared, session_id, frame, deadline)
            .await?;
        if pending.is_some() && session_ready(shared, session_id) {
            pending = None;
        }
        if !shared
            .outbox
            .lock()
            .expect("锁没中毒")
            .contains_key(&session_id)
        {
            break;
        }
    }
    Ok(())
}

async fn write_outbox(
    mut writer: impl AsyncWrite + Unpin,
    receiver: OutboxReceiver,
    write_timeout: Duration,
) -> Result<(), String> {
    let OutboxReceiver { mut frames, close } = receiver;
    let writes = async {
        while let Some(bytes) = frames.recv().await {
            timeout(write_timeout, async {
                writer.write_all(&bytes).await?;
                writer.flush().await
            })
            .await
            .map_err(|_| "控制面写入超时".to_owned())?
            .map_err(|error| format!("写失败：{error}"))?;
        }
        timeout(write_timeout, writer.shutdown())
            .await
            .map_err(|_| "关闭控制面超时".to_owned())?
            .map_err(|error| format!("关闭控制面失败：{error}"))
    };
    tokio::pin!(writes);
    tokio::select! {
        biased;
        close = close => match close {
            Ok(Close::DrainUntil(deadline)) => timeout_at(deadline, &mut writes)
                .await
                .map_err(|_| "控制面关闭通知写入超时".to_owned())?,
            Ok(Close::Abort(reason)) => Err(reason),
            Err(_) => Err("控制出站队列已关闭".to_owned()),
        },
        result = &mut writes => result,
    }
}

/// 在服务器状态锁内按变更顺序入队。出站异常时立即撤销对应会话并分发离场通知。
pub(crate) fn enqueue_actions(shared: &Shared, server: &mut Server, mut actions: Vec<Action>) {
    actions.extend(server.take_close_actions());
    if actions.is_empty() {
        return;
    }
    let mut outbox = shared.outbox.lock().expect("锁没中毒");
    while !actions.is_empty() {
        for action in actions {
            match action {
                Action::Send { to, msg } => {
                    if let Some(sender) = outbox.get(&to)
                        && let Err(reason) = sender.try_enqueue(&msg)
                    {
                        if let Some(sender) = outbox.remove(&to) {
                            sender.stop(Close::Abort(reason));
                        }
                        server.close_session(to);
                    }
                }
                Action::Close {
                    session, message, ..
                } => {
                    if let Some(sender) = outbox.remove(&session) {
                        sender.stop(Close::DrainUntil(Instant::now() + CLOSE_TIMEOUT));
                    }
                    server.close_session(session);
                    if !message.is_empty() {
                        eprintln!("会话 {session} 关闭：{message}");
                    }
                }
            }
        }
        actions = server.take_close_actions();
    }
}

#[cfg(test)]
mod tests {
    use protocol::control::proto::{Error, ErrorCode, Pong};
    use server_core::ServerConfig;

    use super::*;

    fn pong(request_id: u64) -> ControlMessage {
        ControlMessage {
            request_id,
            kind: Some(Kind::Pong(Pong::default())),
            ..ControlMessage::default()
        }
    }

    fn kicked() -> ControlMessage {
        ControlMessage {
            kind: Some(Kind::Error(Error {
                code: ErrorCode::Kicked as u32,
                message: "已退出房间".to_owned(),
                fatal: true,
            })),
            ..ControlMessage::default()
        }
    }

    fn shared() -> Shared {
        Shared {
            server: Server::new(ServerConfig::default()).into(),
            outbox: Default::default(),
            voice_host: String::new(),
            voice_port: 0,
            metrics_interval: Duration::from_secs(60),
            connections: Default::default(),
        }
    }

    #[tokio::test]
    async fn a_full_outbox_revokes_only_its_session() {
        let shared = shared();
        let (slow, slow_rx) = Outbox::new(1);
        let (healthy, mut healthy_rx) = Outbox::new(1);
        {
            let mut server = shared.server.lock().unwrap();
            let slow_id = server.open_session("", [1; 16], now_ms()).unwrap();
            let healthy_id = server.open_session("", [2; 16], now_ms()).unwrap();
            slow.try_enqueue(&pong(1)).unwrap();
            {
                let mut outbox = shared.outbox.lock().unwrap();
                outbox.insert(slow_id, slow);
                outbox.insert(healthy_id, healthy);
            }
            enqueue_actions(
                &shared,
                &mut server,
                vec![
                    Action::Send {
                        to: slow_id,
                        msg: pong(2),
                    },
                    Action::Send {
                        to: healthy_id,
                        msg: pong(3),
                    },
                ],
            );
            assert!(server.session(slow_id).is_none());
            assert!(server.session(healthy_id).is_some());
            let outbox = shared.outbox.lock().unwrap();
            assert!(!outbox.contains_key(&slow_id));
            assert!(outbox.contains_key(&healthy_id));
        }

        let bytes = healthy_rx.frames.try_recv().unwrap();
        let mut chunk = bytes.as_slice();
        let mut framer = Framer::new();
        assert_eq!(framer.consume(&mut chunk).unwrap().unwrap().request_id, 3);

        let (writer, mut peer) = tokio::io::duplex(128);
        let error = write_outbox(writer, slow_rx, WRITE_TIMEOUT)
            .await
            .unwrap_err();
        assert_eq!(error, "控制出站队列已满");
        let mut bytes = Vec::new();
        peer.read_to_end(&mut bytes).await.unwrap();
        assert!(bytes.is_empty());
    }

    #[tokio::test]
    async fn closing_reply_keeps_its_reserved_slot_and_fifo_order() {
        let (outbox, receiver) = Outbox::new(1);
        outbox.try_enqueue(&pong(17)).unwrap();
        outbox.try_enqueue(&kicked()).unwrap();
        outbox.stop(Close::DrainUntil(Instant::now() + CLOSE_TIMEOUT));

        let (writer, mut peer) = tokio::io::duplex(128);
        write_outbox(writer, receiver, WRITE_TIMEOUT).await.unwrap();
        let mut bytes = Vec::new();
        peer.read_to_end(&mut bytes).await.unwrap();
        let mut chunk = bytes.as_slice();
        let mut framer = Framer::new();
        assert_eq!(framer.consume(&mut chunk).unwrap(), Some(pong(17)));
        assert_eq!(framer.consume(&mut chunk).unwrap(), Some(kicked()));
        assert!(framer.consume(&mut chunk).unwrap().is_none());
    }

    #[tokio::test]
    async fn a_stalled_write_hits_the_frame_deadline() {
        let (outbox, receiver) = Outbox::new(1);
        outbox.try_enqueue(&pong(1)).unwrap();
        // 一个字节的对端缓冲且无人读取，确保 write_all 暂停在帧中间。
        let (writer, _peer) = tokio::io::duplex(1);
        let error = write_outbox(writer, receiver, Duration::ZERO)
            .await
            .unwrap_err();
        assert_eq!(error, "控制面写入超时");
    }

    #[tokio::test]
    async fn a_stalled_tls_flush_hits_the_frame_deadline() {
        use std::io;
        use std::pin::Pin;
        use std::task::{Context, Poll};

        struct PendingFlush;

        impl AsyncWrite for PendingFlush {
            fn poll_write(
                self: Pin<&mut Self>,
                _: &mut Context<'_>,
                bytes: &[u8],
            ) -> Poll<io::Result<usize>> {
                Poll::Ready(Ok(bytes.len()))
            }

            fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
                Poll::Pending
            }

            fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
                Poll::Ready(Ok(()))
            }
        }

        let (outbox, receiver) = Outbox::new(1);
        outbox.try_enqueue(&pong(1)).unwrap();
        let error = write_outbox(PendingFlush, receiver, Duration::ZERO)
            .await
            .unwrap_err();
        assert_eq!(error, "控制面写入超时");
    }

    #[tokio::test]
    async fn draining_a_stalled_writer_obeys_the_total_close_deadline() {
        let (outbox, receiver) = Outbox::new(1);
        outbox.try_enqueue(&pong(1)).unwrap();
        outbox.try_enqueue(&kicked()).unwrap();
        outbox.stop(Close::DrainUntil(Instant::now()));
        let (writer, _peer) = tokio::io::duplex(1);
        let error = write_outbox(writer, receiver, WRITE_TIMEOUT)
            .await
            .unwrap_err();
        assert_eq!(error, "控制面关闭通知写入超时");
    }
}
