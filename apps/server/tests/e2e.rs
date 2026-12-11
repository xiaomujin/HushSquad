//! 端到端联调：真 TLS 1.3 控制面 + 真 UDP 语音面，两个客户端。
//!
//! 这一条测试把 P5 的整条链子串起来：TLS 握手 → 导出器派生语音密钥 → 认证 → 进频道 →
//! UDP 绑定 → 语音 fan-out。任何一环的密钥派生不一致（例如上下文拼错一个字节）都会
//! 让 BindAck 解不开，测试立刻红。
//!
//! 证书是**现场用 rcgen 生成**的，所以这条测试不依赖外部 openssl，也不依赖任何网络。

use std::collections::{BTreeMap, VecDeque};
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicU64;
use std::time::Duration;

use client_core::roster::Roster;
use hushsquad_server::{Shared, control, voice};
use protocol::control::proto as pb;
use protocol::control::proto::control_message::Kind;
use protocol::{ControlMessage, Framer, PROTOCOL_VERSION, VoiceHeader, encode_frame};
use server_core::{Server, ServerConfig, UserDb};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpStream, UdpSocket};
use tokio_rustls::TlsConnector;
use tokio_rustls::rustls;
use tokio_rustls::rustls::pki_types::ServerName;
use transport::VoiceKeys;

const TIMEOUT: Duration = Duration::from_secs(10);

/// 现场生成的一张自签证书。
struct TestCert {
    cert_pem: String,
    key_pem: String,
    der: rustls::pki_types::CertificateDer<'static>,
}

fn make_cert() -> TestCert {
    let generated =
        rcgen::generate_simple_self_signed(vec!["localhost".to_owned()]).expect("生成证书");
    TestCert {
        cert_pem: generated.cert.pem(),
        key_pem: generated.signing_key.serialize_pem(),
        der: generated.cert.der().clone(),
    }
}

fn test_dir() -> std::path::PathBuf {
    // Windows 的墙钟粒度可能使并行测试生成同名目录。用进程内序号隔离。
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let dir = std::env::temp_dir().join(format!(
        "hushsquad-e2e-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&dir).expect("建临时目录");
    dir
}

/// 一个跑起来的测试服务器。
struct Harness {
    shared: Arc<Shared>,
    control_addr: std::net::SocketAddr,
    voice_addr: std::net::SocketAddr,
    der: rustls::pki_types::CertificateDer<'static>,
    _control: tokio::task::JoinHandle<()>,
    _voice: tokio::task::JoinHandle<()>,
    _dir: std::path::PathBuf,
}

impl Harness {
    async fn start() -> Self {
        Self::start_with_limits(control::HandshakeLimits::default()).await
    }

    async fn start_with_limits(limits: control::HandshakeLimits) -> Self {
        let cert = make_cert();
        let dir = test_dir();
        let cert_path = dir.join("cert.pem");
        let key_path = dir.join("key.pem");
        std::fs::write(&cert_path, &cert.cert_pem).expect("写证书");
        std::fs::write(&key_path, &cert.key_pem).expect("写私钥");

        let acceptor = control::load_tls(&cert_path, &key_path).expect("加载 TLS");
        let (udp, voice_addr) = voice::bind("127.0.0.1:0").await.expect("绑语音面");

        let mut db = UserDb::new();
        db.add_user(1, "alice", "alice-pw", 1).expect("建用户");
        db.add_user(2, "bob", "bob-pw", 1).expect("建用户");
        db.add_user(3, "carol", "carol-pw", 1).expect("建用户");
        let mut server = Server::new(ServerConfig {
            voice_host: "localhost".to_owned(),
            voice_port: voice_addr.port(),
            ..ServerConfig::default()
        });
        server.set_authenticator(Box::new(db));
        // 两个频道便于测试切换时的成员同步。
        server.add_channel(0, "大厅");
        server.add_channel(0, "小队");

        let shared = Arc::new(Shared {
            server: Mutex::new(server),
            outbox: Mutex::new(BTreeMap::new()),
            voice_host: "localhost".to_owned(),
            voice_port: voice_addr.port(),
            metrics_interval: Duration::from_secs(60),
            connections: AtomicU64::new(0),
        });

        let _voice = voice::serve(udp, Arc::clone(&shared));
        let (listener, control_addr) = control::bind("127.0.0.1:0").await.expect("绑控制面");
        let _control = control::serve_with_limits(listener, Arc::clone(&shared), acceptor, limits);

        Self {
            shared,
            control_addr,
            voice_addr,
            der: cert.der,
            _control,
            _voice,
            _dir: dir,
        }
    }

    fn roots(&self) -> rustls::RootCertStore {
        let mut roots = rustls::RootCertStore::empty();
        roots.add(self.der.clone()).expect("加根证书");
        roots
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self._dir);
    }
}

/// 一个客户端。
struct Client {
    tls: tokio_rustls::client::TlsStream<TcpStream>,
    udp: UdpSocket,
    framer: Framer,
    messages: VecDeque<ControlMessage>,
    announced_voice_addr: std::net::SocketAddr,
    keys: VoiceKeys,
    session_id: u64,
    sender_id: u32,
    voice_token: [u8; 16],
    seq: u32,
    /// 当前频道的 epoch（从 ChannelUpdated 拿）。
    channel_epoch: u16,
    roster: Roster,
}

impl Client {
    async fn connect(harness: &Harness, user: &str, password: &str) -> Self {
        let mut client = Self::open(harness).await;
        client.authenticate(user, password).await;
        client
    }

    async fn authenticate(&mut self, user: &str, password: &str) {
        self.send_control(self.auth(user, password)).await;
        let result = self
            .expect(|m| matches!(m.kind, Some(Kind::AuthResult(_))))
            .await;
        let Some(Kind::AuthResult(result)) = result.kind else {
            unreachable!()
        };
        assert!(result.ok, "{user} 认证失败：{}", result.message);
    }

    async fn open(harness: &Harness) -> Self {
        let client = Self::open_at(harness.control_addr, harness.roots()).await;
        assert_eq!(client.announced_voice_addr, harness.voice_addr);
        client
    }

    async fn open_at(control_addr: std::net::SocketAddr, roots: rustls::RootCertStore) -> Self {
        let tcp = TcpStream::connect(control_addr).await.expect("连控制面");
        let connector = TlsConnector::from(Arc::new(
            rustls::ClientConfig::builder()
                .with_root_certificates(roots)
                .with_no_client_auth(),
        ));
        let name = ServerName::try_from("localhost").expect("服务器名");
        let tls = connector.connect(name, tcp).await.expect("TLS 握手");

        let udp = UdpSocket::bind("127.0.0.1:0").await.expect("绑客户端 UDP");

        let mut client = Self {
            tls,
            udp,
            framer: Framer::new(),
            messages: VecDeque::new(),
            announced_voice_addr: control_addr,
            keys: VoiceKeys::zeroed(),
            session_id: 0,
            sender_id: 0,
            voice_token: [0u8; 16],
            seq: 0,
            channel_epoch: 0,
            roster: Roster::new(),
        };

        client.send_control(client.hello()).await;
        let hello = client
            .expect(|m| matches!(m.kind, Some(Kind::ServerHello(_))))
            .await;
        let Some(Kind::ServerHello(hello)) = hello.kind else {
            unreachable!()
        };
        client.session_id = hello.session_id;
        client.sender_id = hello.sender_id;
        client.voice_token =
            <[u8; 16]>::try_from(hello.voice_token.as_slice()).expect("token 16 B");
        client
            .announced_voice_addr
            .set_port(u16::try_from(hello.voice_port).expect("语音端口"));

        // 导出语音密钥：上下文必须和服务器算的一模一样。
        let context = transport::exporter_context(client.session_id, &client.voice_token);
        let mut exporter = [0u8; transport::EXPORTER_LEN];
        exporter = client
            .tls
            .get_ref()
            .1
            .export_keying_material(exporter, transport::EXPORTER_LABEL, Some(&context))
            .expect("客户端导出器");
        client.keys =
            transport::derive_voice_keys(&exporter, client.session_id, hello.key_epoch as u16);
        client
    }

    fn hello(&self) -> ControlMessage {
        ControlMessage {
            protocol: PROTOCOL_VERSION,
            request_id: 1,
            kind: Some(Kind::ClientHello(pb::ClientHello {
                protocol_min: 1,
                protocol_max: 1,
                client_version: "e2e".to_owned(),
                platform: "test".to_owned(),
                device_id: String::new(),
                caps: 0,
            })),
        }
    }

    fn auth(&self, user: &str, password: &str) -> ControlMessage {
        ControlMessage {
            protocol: PROTOCOL_VERSION,
            request_id: 2,
            kind: Some(Kind::Auth(pb::Auth {
                method: Some(pb::auth::Method::Password(pb::PasswordAuth {
                    username: user.to_owned(),
                    password: password.to_owned(),
                })),
                client_nonce: String::new(),
            })),
        }
    }

    async fn send_control(&mut self, msg: ControlMessage) {
        let mut frame = Vec::new();
        encode_frame(&msg, &mut frame).expect("编码");
        self.tls.write_all(&frame).await.expect("写控制面");
    }

    /// 读到第一条满足条件的消息。
    async fn expect<F>(&mut self, predicate: F) -> ControlMessage
    where
        F: Fn(&ControlMessage) -> bool,
    {
        let fut = async {
            let mut buf = vec![0u8; 8192];
            loop {
                while let Some(msg) = self.messages.pop_front() {
                    self.roster.apply(&msg);
                    if predicate(&msg) {
                        return msg;
                    }
                }
                let n = self.tls.read(&mut buf).await.expect("读控制面");
                assert!(n > 0, "服务器关了连接");
                let mut chunk = &buf[..n];
                while let Some(msg) = self.framer.consume(&mut chunk).expect("分帧") {
                    self.messages.push_back(msg);
                }
            }
        };
        tokio::time::timeout(TIMEOUT, fut)
            .await
            .expect("等消息超时")
    }

    async fn request_join(&mut self, channel_id: u32) {
        self.send_control(ControlMessage {
            protocol: PROTOCOL_VERSION,
            request_id: 3,
            kind: Some(Kind::JoinChannel(pb::JoinChannel {
                channel_id,
                password: String::new(),
            })),
        })
        .await;
    }

    async fn join(&mut self, channel_id: u32) {
        self.request_join(channel_id).await;
        let sender_id = self.sender_id;
        self.expect(|m| {
            matches!(&m.kind, Some(Kind::UserJoined(joined)) if joined.user.as_ref().is_some_and(|u| u.sender_id == sender_id && u.channel_id == channel_id))
        }).await;
        // 成员一变 epoch 就变，服务器会把新快照推过来；发包必须用这个新的。
        self.expect(|m| {
            matches!(&m.kind, Some(Kind::ChannelUpdated(update)) if update.channel.as_ref().is_some_and(|c| c.channel_id == channel_id))
        }).await;
        self.channel_epoch = self.roster.channels()[&channel_id].epoch;
        assert_ne!(self.channel_epoch, 0);
    }

    /// Drain everything queued before the Pong, applying it to the production roster.
    async fn sync_roster(&mut self) {
        self.send_control(ControlMessage {
            protocol: PROTOCOL_VERSION,
            request_id: 4,
            kind: Some(Kind::Ping(pb::Ping { ts_us: 0 })),
        })
        .await;
        self.expect(|m| m.request_id == 4 && matches!(m.kind, Some(Kind::Pong(_))))
            .await;
    }

    /// 等一条 ChannelUpdated 并把 epoch 更新到最新。
    ///
    /// 别人进/出频道会让 epoch 前进，服务器会推新快照过来 —— 发包前必须把它消费掉，
    /// 否则客户端还在用旧 epoch，服务器一律判「过期」。
    async fn sync_epoch(&mut self) {
        let updated = self
            .expect(|m| matches!(m.kind, Some(Kind::ChannelUpdated(_))))
            .await;
        let Some(Kind::ChannelUpdated(update)) = updated.kind else {
            unreachable!()
        };
        self.channel_epoch = update.channel.expect("有频道").channel_epoch as u16;
    }

    /// 绑定语音面并校验 BindAck。
    async fn bind_voice(&self, server: std::net::SocketAddr) {
        let mut buf = [0u8; 64];
        let n = protocol::voice::encode_bind(&self.voice_token, &mut buf);
        self.udp.send_to(&buf[..n], server).await.expect("发 Bind");

        let mut rbuf = [0u8; 1500];
        let (n, _) = tokio::time::timeout(TIMEOUT, self.udp.recv_from(&mut rbuf))
            .await
            .expect("等 BindAck 超时")
            .expect("收 BindAck");
        let packet = transport::open_packet(
            &self.keys.s2c,
            &mut rbuf[..n],
            protocol::Direction::ServerToClient,
        )
        .expect("BindAck 必须能用导出的 s2c 密钥解开");
        let (_, sender_id) =
            protocol::voice::parse_bind_ack_payload(packet.body()).expect("BindAck 载荷");
        assert_eq!(sender_id, self.sender_id);
    }

    async fn send_voice(&mut self, server: std::net::SocketAddr, payload: &[u8]) {
        let header = VoiceHeader {
            flags: 0,
            red_len: 0,
            channel_epoch: self.channel_epoch,
            sender_id: self.sender_id,
            seq: self.seq,
            timestamp: self.seq.wrapping_mul(480),
            opus_len: payload.len() as u16,
        };
        self.seq += 1;
        let mut buf = vec![0u8; protocol::HEADER_LEN + payload.len() + protocol::TAG_LEN];
        let n = transport::seal_packet(&self.keys.c2s, header, payload, &mut buf).expect("加密");
        self.udp.send_to(&buf[..n], server).await.expect("发语音");
    }

    async fn recv_voice(&self) -> Vec<u8> {
        let mut rbuf = [0u8; 1500];
        let (n, _) = tokio::time::timeout(TIMEOUT, self.udp.recv_from(&mut rbuf))
            .await
            .expect("等语音超时")
            .expect("收语音");
        let packet = transport::open_packet(
            &self.keys.s2c,
            &mut rbuf[..n],
            protocol::Direction::ServerToClient,
        )
        .expect("语音必须能用导出的 s2c 密钥解开");
        packet.payload().to_vec()
    }
}
#[tokio::test]
async fn production_start_announces_the_actual_udp_port() {
    use hushsquad_server::{SqliteAuth, config::Config};

    let dir = test_dir();
    let cert = make_cert();
    let mut config = Config {
        cert: dir.join("cert.pem"),
        key: dir.join("key.pem"),
        db: dir.join("server.db"),
        control_bind: "127.0.0.1:0".to_owned(),
        ..Config::default()
    };
    std::fs::write(&config.cert, &cert.cert_pem).unwrap();
    std::fs::write(&config.key, &cert.key_pem).unwrap();
    let auth = SqliteAuth::open(&config.db, true, 200).unwrap();
    let hash = UserDb::hash_password("alice-pw").unwrap();
    auth.with_store(|store| store.add_user("alice", &hash, server_core::perms::MEMBER))
        .unwrap();
    drop(auth);

    for expected_port in [Some(64_739), None] {
        if expected_port.is_none() {
            config.voice_bind = "127.0.0.1:0".to_owned();
        }
        let running = hushsquad_server::start(&config).await.unwrap();
        assert_ne!(running.voice_addr.port(), 0);
        if let Some(port) = expected_port {
            assert_eq!(running.voice_addr.port(), port);
        }
        let mut roots = rustls::RootCertStore::empty();
        roots.add(cert.der.clone()).unwrap();
        let mut alice = Client::open_at(running.control_addr, roots).await;
        assert_eq!(alice.announced_voice_addr.port(), running.voice_addr.port());
        alice.authenticate("alice", "alice-pw").await;
        alice.join(1).await;
        alice.bind_voice(alice.announced_voice_addr).await;
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn production_restart_keeps_deleted_channel_ids_retired() {
    use hushsquad_server::{SqliteAuth, config::Config};
    use store::channels::{ChannelRow, ChannelSnapshot};

    let dir = test_dir();
    let cert = make_cert();
    let config = Config {
        cert: dir.join("cert.pem"),
        key: dir.join("key.pem"),
        db: dir.join("server.db"),
        control_bind: "127.0.0.1:0".to_owned(),
        voice_bind: "127.0.0.1:0".to_owned(),
        ..Config::default()
    };
    std::fs::write(&config.cert, &cert.cert_pem).unwrap();
    std::fs::write(&config.key, &cert.key_pem).unwrap();
    let auth = SqliteAuth::open(&config.db, true, 200).unwrap();
    auth.with_store(|store| {
        let hash = UserDb::hash_password("alice-pw").unwrap();
        store.add_user("alice", &hash, server_core::perms::OWNER_ROLE)?;
        store.channels().replace_all(&ChannelSnapshot {
            rows: [(1, "大厅", 0), (17, "旧房间", 1024)]
                .into_iter()
                .enumerate()
                .map(|(position, (channel_id, name, max_users))| ChannelRow {
                    channel_id,
                    parent_id: 0,
                    name: name.to_owned(),
                    position: position as u32,
                    max_users,
                    flags: 0,
                    description: String::new(),
                })
                .collect(),
            id_high_water: 17,
        })
    })
    .unwrap();
    drop(auth);

    let mut roots = rustls::RootCertStore::empty();
    roots.add(cert.der).unwrap();
    {
        let running = hushsquad_server::start(&config).await.unwrap();
        let mut alice = Client::open_at(running.control_addr, roots.clone()).await;
        alice.authenticate("alice", "alice-pw").await;
        alice.sync_roster().await;
        assert_eq!(
            alice.roster.channels()[&17].max_users,
            protocol::MAX_CHANNEL_USERS
        );
        alice
            .send_control(ControlMessage {
                protocol: PROTOCOL_VERSION,
                request_id: 5,
                kind: Some(Kind::DeleteChannel(pb::DeleteChannel { channel_id: 17 })),
            })
            .await;
        alice.sync_roster().await;
        assert!(!alice.roster.channels().contains_key(&17));
    }
    {
        let running = hushsquad_server::start(&config).await.unwrap();
        let mut alice = Client::open_at(running.control_addr, roots).await;
        alice.authenticate("alice", "alice-pw").await;
        alice
            .send_control(ControlMessage {
                protocol: PROTOCOL_VERSION,
                request_id: 5,
                kind: Some(Kind::CreateChannel(pb::CreateChannel {
                    name: "新房间".to_owned(),
                    ..Default::default()
                })),
            })
            .await;
        alice.sync_roster().await;
        assert_eq!(alice.roster.channels()[&18].name, "新房间");
        assert!(alice.roster.channels().contains_key(&1));
        assert!(!alice.roster.channels().contains_key(&17));
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// 两个人隔着真 TLS + 真 UDP 说话：bob 收到 alice 的帧，alice 收不到自己的。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_clients_talk_over_tls_and_udp() {
    let harness = Harness::start().await;

    let mut alice = Client::connect(&harness, "alice", "alice-pw").await;
    let mut bob = Client::connect(&harness, "bob", "bob-pw").await;
    assert_ne!(alice.session_id, bob.session_id);
    assert_ne!(alice.sender_id, bob.sender_id);

    // 频道 id 是服务器分配的，从 ChannelSync 里拿。
    let sync = alice
        .expect(|m| matches!(m.kind, Some(Kind::ChannelSync(_))))
        .await;
    let Some(Kind::ChannelSync(sync)) = sync.kind else {
        unreachable!()
    };
    let channel = sync.channels[0].channel_id;

    alice.join(channel).await;
    bob.join(channel).await;
    // bob 进来让 epoch 又前进了一次：alice 必须先消化这条 ChannelUpdated。
    alice.sync_epoch().await;

    alice.bind_voice(harness.voice_addr).await;
    bob.bind_voice(harness.voice_addr).await;

    alice
        .send_voice(harness.voice_addr, b"hello-from-alice")
        .await;
    assert_eq!(bob.recv_voice().await, b"hello-from-alice");

    bob.send_voice(harness.voice_addr, b"hello-from-bob").await;
    assert_eq!(alice.recv_voice().await, b"hello-from-bob");

    // 自己不该收到自己的：两个人都只收到 1 帧，再等一会也不该多。
    let mut probe = [0u8; 64];
    let quiet =
        tokio::time::timeout(Duration::from_millis(200), alice.udp.recv_from(&mut probe)).await;
    assert!(quiet.is_err(), "alice 收到了不该有的包");

    let server = harness.shared.server.lock().expect("锁没中毒");
    assert_eq!(server.metrics().binds, 2);
    assert_eq!(server.metrics().fanout_copies, 2);
    assert_eq!(server.metrics().dropped_total(), 0);
    assert_eq!(server.session_count(), 2);
}

/// 认证失败必须断开，而且**不能**给客户端任何语音密钥。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_bad_password_is_rejected_over_tls() {
    let harness = Harness::start().await;

    let tcp = TcpStream::connect(harness.control_addr)
        .await
        .expect("连控制面");
    let connector = TlsConnector::from(Arc::new(
        rustls::ClientConfig::builder()
            .with_root_certificates(harness.roots())
            .with_no_client_auth(),
    ));
    let name = ServerName::try_from("localhost").expect("服务器名");
    let mut tls = connector.connect(name, tcp).await.expect("TLS 握手");

    let mut framer = Framer::new();
    let write = |msg: ControlMessage| {
        let mut frame = Vec::new();
        encode_frame(&msg, &mut frame).expect("编码");
        frame
    };
    let hello = write(ControlMessage {
        protocol: PROTOCOL_VERSION,
        request_id: 1,
        kind: Some(Kind::ClientHello(pb::ClientHello {
            protocol_min: 1,
            protocol_max: 1,
            ..Default::default()
        })),
    });
    tls.write_all(&hello).await.expect("写 hello");
    tls.write_all(&write(ControlMessage {
        protocol: PROTOCOL_VERSION,
        request_id: 2,
        kind: Some(Kind::Auth(pb::Auth {
            method: Some(pb::auth::Method::Password(pb::PasswordAuth {
                username: "alice".to_owned(),
                password: "wrong".to_owned(),
            })),
            client_nonce: String::new(),
        })),
    }))
    .await
    .expect("写 auth");

    let mut buf = vec![0u8; 8192];
    let mut saw_reject = false;
    let deadline = tokio::time::Instant::now() + TIMEOUT;
    while tokio::time::Instant::now() < deadline && !saw_reject {
        let Ok(n) = tls.read(&mut buf).await else {
            break;
        };
        if n == 0 {
            break;
        }
        let mut chunk = &buf[..n];
        while let Some(msg) = framer.consume(&mut chunk).expect("分帧") {
            if let Some(Kind::AuthResult(result)) = msg.kind {
                assert!(!result.ok);
                assert_eq!(result.error_code, pb::ErrorCode::AuthFailed as u32);
                saw_reject = true;
            }
        }
    }
    assert!(saw_reject, "没收到认证失败");

    let server = harness.shared.server.lock().expect("锁没中毒");
    assert_eq!(server.metrics().auth_failures, 1);
    assert_eq!(server.metrics().binds, 0, "没认证成功就不该有语音绑定");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn clients_keep_seeing_each_other_after_switching_channels() {
    let harness = Harness::start().await;
    let mut alice = Client::connect(&harness, "alice", "alice-pw").await;
    let mut bob = Client::connect(&harness, "bob", "bob-pw").await;
    let mut carol = Client::connect(&harness, "carol", "carol-pw").await;
    alice.join(1).await;
    bob.join(1).await;
    carol.join(1).await;

    alice.join(2).await;
    // Bob has already processed Alice's move before entering the same channel.
    bob.sync_roster().await;
    bob.join(2).await;
    alice.sync_roster().await;
    assert_eq!(
        alice.roster.members_in(2).count(),
        2,
        "Alice should see Bob"
    );
    assert_eq!(bob.roster.members_in(2).count(), 2, "Bob should see Alice");
    carol.sync_roster().await;
    assert_eq!(carol.roster.members_in(1).count(), 1);
    assert_eq!(carol.roster.members_in(2).count(), 2);

    // Clicking the current channel again must neither hide anyone nor change the voice epoch.
    let epoch = alice.roster.channels()[&2].epoch;
    tokio::join!(alice.request_join(2), bob.request_join(2));
    tokio::join!(alice.sync_roster(), bob.sync_roster());
    assert_eq!(alice.roster.members_in(2).count(), 2);
    assert_eq!(bob.roster.members_in(2).count(), 2);
    assert_eq!(alice.roster.channels()[&2].epoch, epoch);

    // Independent TLS connections switch concurrently. Each must converge on the same roster and epoch.
    tokio::join!(alice.join(1), bob.join(1));
    tokio::join!(alice.sync_roster(), bob.sync_roster(), carol.sync_roster());
    let epoch = harness
        .shared
        .server
        .lock()
        .unwrap()
        .channel(1)
        .unwrap()
        .epoch;
    for client in [&alice, &bob, &carol] {
        assert_eq!(client.roster.members_in(1).count(), 3);
        assert_eq!(client.roster.members_in(2).count(), 0);
        assert_eq!(client.roster.channels()[&1].epoch, epoch);
    }

    // A socket going away bumps the server epoch. The remaining client needs both updates.
    let bob_user_id = bob.roster.self_user_id();
    drop(bob);
    alice
        .expect(|m| matches!(&m.kind, Some(Kind::UserLeft(left)) if left.user_id == bob_user_id))
        .await;
    tokio::join!(alice.sync_roster(), carol.sync_roster());
    assert_eq!(alice.roster.members_in(1).count(), 2);
    assert_eq!(carol.roster.members_in(1).count(), 2);
    let epoch = harness
        .shared
        .server
        .lock()
        .unwrap()
        .channel(1)
        .unwrap()
        .epoch;
    alice.channel_epoch = alice.roster.channels()[&1].epoch;
    carol.channel_epoch = carol.roster.channels()[&1].epoch;
    assert_eq!(alice.channel_epoch, epoch);
    assert_eq!(carol.channel_epoch, epoch);
    alice.bind_voice(harness.voice_addr).await;
    carol.bind_voice(harness.voice_addr).await;
    alice
        .send_voice(harness.voice_addr, b"after-departure")
        .await;
    assert_eq!(carol.recv_voice().await, b"after-departure");
}

#[derive(Debug)]
struct Pause {
    entered: Arc<tokio::sync::Notify>,
    release: Mutex<std::sync::mpsc::Receiver<()>>,
}

impl Pause {
    fn new() -> (Self, Arc<tokio::sync::Notify>, std::sync::mpsc::Sender<()>) {
        let entered = Arc::new(tokio::sync::Notify::new());
        let (release, receiver) = std::sync::mpsc::channel();
        (
            Self {
                entered: Arc::clone(&entered),
                release: Mutex::new(receiver),
            },
            entered,
            release,
        )
    }

    fn wait(&self) -> bool {
        self.entered.notify_one();
        self.release.lock().unwrap().recv_timeout(TIMEOUT).is_ok()
    }
}

impl server_core::Authenticator for Pause {
    fn authenticate(
        &self,
        _: server_core::AuthMethod<'_>,
    ) -> Result<server_core::AuthOutcome, server_core::auth::AuthError> {
        if !self.wait() {
            return Err(server_core::auth::AuthError::Internal);
        }
        Ok(server_core::AuthOutcome {
            user_id: 3,
            name: "carol".to_owned(),
            perms: server_core::perms::MEMBER,
            device_token: Vec::new(),
        })
    }
}

impl server_core::ChannelStore for Pause {
    fn load(&self) -> Result<server_core::ChannelSnapshot, String> {
        Ok(server_core::ChannelSnapshot::default())
    }

    fn save(&self, _: &server_core::ChannelSnapshot) -> Result<(), String> {
        self.wait()
            .then_some(())
            .ok_or_else(|| "没有收到测试释放信号".to_owned())
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn handshake_deadlines_release_capacity_and_keep_voice_working() {
    let harness = Harness::start_with_limits(control::HandshakeLimits {
        max_pending: 1,
        tls_timeout: Duration::from_secs(2),
        auth_timeout: Duration::from_secs(4),
    })
    .await;
    let mut alice = Client::connect(&harness, "alice", "alice-pw").await;
    let mut bob = Client::connect(&harness, "bob", "bob-pw").await;
    alice.join(1).await;
    bob.join(1).await;
    alice.sync_epoch().await;
    alice.bind_voice(harness.voice_addr).await;
    bob.bind_voice(harness.voice_addr).await;

    // 一个 TCP 客户端未开始 TLS，须按 TLS 期限关闭，且不分配核心会话。
    let mut tcp = TcpStream::connect(harness.control_addr).await.unwrap();
    let mut byte = [0u8; 1];
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(3), tcp.read(&mut byte))
            .await
            .expect("等待 TLS 期限")
            .expect("被关闭的 TCP"),
        0
    );
    assert_eq!(harness.shared.server.lock().unwrap().session_count(), 2);

    let (auth, auth_started, finish_auth) = Pause::new();
    harness
        .shared
        .server
        .lock()
        .unwrap()
        .set_authenticator(Box::new(auth));
    let mut carol = Client::open(&harness).await;
    let session_id = carol.session_id;
    carol.send_control(carol.auth("carol", "carol-pw")).await;
    tokio::time::timeout(TIMEOUT, auth_started.notified())
        .await
        .unwrap();

    let mut excess = TcpStream::connect(harness.control_addr).await.unwrap();
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(1), excess.read(&mut byte))
            .await
            .expect("满额时立即关闭新连接")
            .expect("被关闭的 TCP"),
        0
    );
    alice
        .send_voice(harness.voice_addr, b"waiting-for-auth")
        .await;
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(1), bob.recv_voice())
            .await
            .unwrap(),
        b"waiting-for-auth"
    );

    let closed = tokio::time::timeout(Duration::from_secs(6), carol.tls.read(&mut byte))
        .await
        .expect("等待应用认证期限");
    assert!(matches!(closed, Ok(0)) || closed.is_err());
    assert!(
        harness
            .shared
            .server
            .lock()
            .unwrap()
            .session(session_id)
            .is_none()
    );
    bob.send_voice(harness.voice_addr, b"after-timeout").await;
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(1), alice.recv_voice())
            .await
            .unwrap(),
        b"after-timeout"
    );

    finish_auth.send(()).unwrap();
    alice.sync_roster().await;
    assert!(
        !harness
            .shared
            .server
            .lock()
            .unwrap()
            .drain_events()
            .into_iter()
            .any(|event| {
                matches!(event, server_core::Event::AuthOk { session, .. } if session == session_id)
            })
    );
    // 认证期限后，新连接能完成认证并使用控制面。
    let mut db = UserDb::new();
    db.add_user(3, "carol", "carol-pw", server_core::perms::MEMBER)
        .unwrap();
    harness
        .shared
        .server
        .lock()
        .unwrap()
        .set_authenticator(Box::new(db));
    let mut replacement = Client::connect(&harness, "carol", "carol-pw").await;
    assert_ne!(replacement.session_id, session_id);
    replacement.sync_roster().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn voice_continues_during_blocking_control_work() {
    let harness = Harness::start().await;
    let mut alice = Client::connect(&harness, "alice", "alice-pw").await;
    let mut bob = Client::connect(&harness, "bob", "bob-pw").await;
    alice.join(1).await;
    bob.join(1).await;
    alice.sync_epoch().await;
    alice.bind_voice(harness.voice_addr).await;
    bob.bind_voice(harness.voice_addr).await;

    let (auth, auth_started, finish_auth) = Pause::new();
    harness
        .shared
        .server
        .lock()
        .unwrap()
        .set_authenticator(Box::new(auth));
    let mut carol = Client::open(&harness).await;
    let carol_session = carol.session_id;
    carol.send_control(carol.auth("carol", "carol-pw")).await;
    tokio::time::timeout(TIMEOUT, auth_started.notified())
        .await
        .unwrap();
    alice.send_voice(harness.voice_addr, b"during-auth").await;
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(2), bob.recv_voice())
            .await
            .unwrap(),
        b"during-auth"
    );

    drop(carol);
    tokio::time::timeout(Duration::from_secs(2), async {
        while harness
            .shared
            .server
            .lock()
            .unwrap()
            .session(carol_session)
            .is_some()
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("认证等待期间也应观察到连接关闭");
    finish_auth.send(()).unwrap();
    alice.sync_roster().await;
    assert!(!harness.shared.server.lock().unwrap().drain_events().into_iter().any(|event| {
        matches!(event, server_core::Event::AuthOk { session, .. } if session == carol_session)
    }));

    let (store, save_started, finish_save) = Pause::new();
    {
        let mut server = harness.shared.server.lock().unwrap();
        server.set_channel_store(Box::new(store));
        server.session_mut(alice.session_id).unwrap().perms = server_core::perms::OWNER_ROLE;
    }
    alice
        .send_control(ControlMessage {
            protocol: PROTOCOL_VERSION,
            request_id: 5,
            kind: Some(Kind::CreateChannel(pb::CreateChannel {
                name: "另一个频道".to_owned(),
                ..Default::default()
            })),
        })
        .await;
    tokio::time::timeout(TIMEOUT, save_started.notified())
        .await
        .unwrap();
    alice.send_voice(harness.voice_addr, b"during-save").await;
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(2), bob.recv_voice())
            .await
            .unwrap(),
        b"during-save"
    );
    finish_save.send(()).unwrap();
    alice.sync_roster().await;
    assert!(
        alice
            .roster
            .channels()
            .values()
            .any(|channel| channel.name == "另一个频道")
    );
}
