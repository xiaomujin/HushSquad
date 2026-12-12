//! 端到端联调：这个二进制自己的代码路径对着同进程里的一台真服务器跑一遍。
//!
//! 覆盖的是**用户实际会走的那几条路**：
//!
//! - 不带 --user 时按设备号匿名进入，服务器自动建号；
//! - 账号 + 密码登录，之后同一台机器凭下发的设备 token 免密；
//! - 证书默认 TOFU：第一次记住指纹，换了证书就拒绝；
//! - `--ca` 仍然可用。
//!
//! 两个客户端都不碰声卡：一个用合成正弦音当麦克风（--tone），另一个只听。

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::time::Duration;

use hushsquad_client::host::{
    AccountView, Command, Host, LocalSettings, MetersView, NetView, Phase, PttState, StateView,
};
use hushsquad_client::{Config, Summary};
use hushsquad_server::SqliteAuth;
use hushsquad_server::{Shared, control, voice};
use server_core::{Server, ServerConfig};
use tokio::task::JoinHandle;
use tokio_rustls::TlsAcceptor;

/// 一台跑起来的服务器 + 它的自签证书。
struct Harness {
    shared: Arc<Shared>,
    control_addr: SocketAddr,
    cert: PathBuf,
    dir: PathBuf,
    _control: JoinHandle<()>,
    _voice: JoinHandle<()>,
}

impl Harness {
    fn start(runtime: &tokio::runtime::Runtime, users: &[(&str, &str)]) -> Self {
        Self::start_with_voice_host(runtime, users, "127.0.0.1")
    }

    /// `voice_host` 传 `""` 就是「服务器不宣告语音地址」那种部署（云主机的默认形态）。
    fn start_with_voice_host(
        runtime: &tokio::runtime::Runtime,
        users: &[(&str, &str)],
        voice_host: &str,
    ) -> Self {
        let generated =
            rcgen::generate_simple_self_signed(vec!["localhost".to_owned()]).expect("生成证书");
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "hushsquad-client-e2e-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).expect("建临时目录");
        let cert = dir.join("cert.pem");
        let key = dir.join("key.pem");
        std::fs::write(&cert, generated.cert.pem()).expect("写证书");
        std::fs::write(&key, generated.signing_key.serialize_pem()).expect("写私钥");

        let acceptor = control::load_tls(&cert, &key).expect("加载 TLS");
        let auth_db = dir.join("server.db");
        let (shared, control_addr, control_task, voice_task) =
            runtime.block_on(setup(acceptor, users, &auth_db, voice_host));

        Self {
            shared,
            control_addr,
            cert,
            dir,
            _control: control_task,
            _voice: voice_task,
        }
    }

    /// 客户端配置：走真实的参数解析，只把本地库指到临时目录。
    fn config(&self, args: &[&str], db: &Path) -> Config {
        let mut argv: Vec<String> = vec![
            "--server".to_owned(),
            self.control_addr.to_string(),
            "--server-name".to_owned(),
            "localhost".to_owned(),
            "--no-mic".to_owned(),
            "--no-speaker".to_owned(),
            "--chain".to_owned(),
            "none".to_owned(),
            "--bind".to_owned(),
            "127.0.0.1:0".to_owned(),
            "--stats-interval".to_owned(),
            "0".to_owned(),
            // 打点默认 5 秒，而测试只跑 3 秒 —— 显式调密一点才测得到 RTT。
            "--probe-interval".to_owned(),
            "1".to_owned(),
            "--quiet".to_owned(),
            "--run-for".to_owned(),
            "3".to_owned(),
            "--db".to_owned(),
            db.display().to_string(),
        ];
        argv.extend(args.iter().map(|s| (*s).to_owned()));
        Config::parse(argv.into_iter()).expect("解析客户端参数")
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

async fn setup(
    acceptor: TlsAcceptor,
    users: &[(&str, &str)],
    auth_db: &std::path::Path,
    voice_host: &str,
) -> (Arc<Shared>, SocketAddr, JoinHandle<()>, JoinHandle<()>) {
    let (udp, voice_addr) = voice::bind("127.0.0.1:0").await.expect("绑语音面");

    let auth = SqliteAuth::open(auth_db, true, 200).expect("账号库");
    auth.with_store(|store| {
        for (user, password) in users {
            let hash = server_core::UserDb::hash_password(password).expect("哈希");
            store.add_user(user, &hash, 1).expect("建号");
        }
    });
    let mut server = Server::new(ServerConfig {
        // 默认用字面 IP：客户端要 lookup 它，别让 localhost 解析到 ::1 上去。
        // 传空串的那条用例走的是「客户端沿用控制面对端地址」，不需要 lookup。
        voice_host: voice_host.to_owned(),
        voice_port: voice_addr.port(),
        ..ServerConfig::default()
    });
    server.set_authenticator(Box::new(auth));
    server.add_channel(0, "大厅");

    let shared = Arc::new(Shared {
        server: std::sync::Mutex::new(server),
        outbox: std::sync::Mutex::new(std::collections::BTreeMap::new()),
        voice_host: voice_host.to_owned(),
        voice_port: voice_addr.port(),
        metrics_interval: Duration::from_secs(3600),
        connections: AtomicU64::new(0),
    });

    let voice_task = voice::serve(udp, Arc::clone(&shared));
    let (listener, control_addr) = control::bind("127.0.0.1:0").await.expect("绑控制面");
    let control_task = control::serve(listener, Arc::clone(&shared), acceptor);
    (shared, control_addr, control_task, voice_task)
}

fn spawn_client(config: Config) -> std::thread::JoinHandle<Result<Summary, String>> {
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("起客户端运行时");
        runtime.block_on(hushsquad_client::run(config))
    })
}

impl Harness {
    /// 服务器账号库里有多少个账号（用来断言「同一个设备号没被重复建号」）。
    fn account_count(&self) -> u32 {
        let store =
            store::server::ServerStore::open(&self.dir.join("server.db")).expect("打开账号库");
        store.count().expect("数账号")
    }

    /// 匿名账号数。
    fn anonymous_count(&self) -> u32 {
        let store =
            store::server::ServerStore::open(&self.dir.join("server.db")).expect("打开账号库");
        store.anonymous_count().expect("数匿名账号")
    }
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("起服务器运行时")
}

#[test]
fn using_only_a_server_address_works_and_is_anonymous() {
    // 用户抱怨的就是这一步太复杂：现在只要一个 --server。
    let runtime = runtime();
    let harness = Harness::start(&runtime, &[("alice", "alice-pw")]);
    // 两个客户端 = 两台机器，各自一个设备号（同一个库会被服务器当成同一个账号）。
    let sender_db = harness.dir.join("sender.db");
    let receiver_db = harness.dir.join("receiver.db");

    let mut sender_config = harness.config(&[], &sender_db);
    sender_config.tone = Some(440.0);
    let receiver_config = harness.config(&[], &receiver_db);

    // 两个都先起来再 join：写成「spawn → join → spawn」会变成串行，
    // 先跑完的那个退出时对方还没进频道，于是谁都听不到谁。
    let sender = spawn_client(sender_config);
    let receiver = spawn_client(receiver_config);
    let sender = sender
        .join()
        .expect("线程没 panic")
        .expect("匿名客户端跑失败");
    let receiver = receiver
        .join()
        .expect("线程没 panic")
        .expect("匿名客户端跑失败");

    assert!(
        sender.tick_hz > 90.0,
        "实际 tick 只有 {:.1} Hz，10 ms 节奏没跑起来",
        sender.tick_hz
    );
    assert!(
        sender.frames_out > 250,
        "上行太少：{} 包",
        sender.frames_out
    );
    let metrics = {
        let server = harness.shared.server.lock().expect("锁没中毒");
        server.metrics().to_json()
    };
    assert!(
        receiver.frames_in > 100,
        "下行太少：{} 包；服务器：{metrics}",
        receiver.frames_in
    );
    assert_eq!(receiver.recv_errors, 0, "有包解不开");
    assert!(receiver.rtt_p50_us.is_some(), "一个 RTT 样本都没有");

    // 服务器那边：两个匿名账号，各自绑了自己那台设备。
    let server = harness.shared.server.lock().expect("锁没中毒");
    let metrics = server.metrics();
    assert_eq!(metrics.binds, 2, "两个客户端都该绑定语音面");
    assert!(metrics.fanout_copies > 0, "服务器没做过 fan-out");
    drop(server);
    assert_eq!(harness.anonymous_count(), 2, "两台机器应当各建一个匿名账号");
}

#[test]
fn empty_voice_host_follows_the_control_connection() {
    // 云主机的默认形态：服务器不宣告语音地址（`ServerHello.voice_host = ""`），
    // 客户端得沿用自己连控制面时**实际用到的那个地址**。
    // 这条测试是那个默认值的机器证明 —— 以前服务器会猜一个本机局域网 IP，
    // 云主机上猜出来是 10.x，客户端照着连，语音面就永远通不了。
    let runtime = runtime();
    let harness = Harness::start_with_voice_host(&runtime, &[], "");
    let sender_db = harness.dir.join("sender.db");
    let receiver_db = harness.dir.join("receiver.db");

    let mut sender_config = harness.config(&[], &sender_db);
    sender_config.tone = Some(440.0);
    let receiver_config = harness.config(&[], &receiver_db);

    let sender = spawn_client(sender_config);
    let receiver = spawn_client(receiver_config);
    let sender = sender.join().expect("线程没 panic").expect("发送端跑失败");
    let receiver = receiver
        .join()
        .expect("线程没 panic")
        .expect("接收端跑失败");

    assert!(
        sender.frames_out > 250,
        "上行太少：{} 包",
        sender.frames_out
    );
    assert!(
        receiver.frames_in > 100,
        "语音面没通：只收到 {} 包（voice_host 为空时应当沿用控制面的对端地址）",
        receiver.frames_in
    );
    assert_eq!(receiver.recv_errors, 0, "有包解不开");

    let server = harness.shared.server.lock().expect("锁没中毒");
    assert_eq!(server.metrics().binds, 2, "两个客户端都该绑定语音面");
}

#[test]
fn the_same_machine_keeps_the_same_anonymous_identity() {
    // 「凭设备号进」的意义在于：换个进程、换个目录还是同一个人。
    let runtime = runtime();
    let harness = Harness::start(&runtime, &[]);
    let db = harness.dir.join("client.db");

    let mut first_config = harness.config(&[], &db);
    first_config.tone = Some(440.0);
    let first = spawn_client(first_config)
        .join()
        .expect("线程没 panic")
        .expect("第一次跑失败");
    let mut second_config = harness.config(&[], &db);
    second_config.tone = Some(440.0);
    let second = spawn_client(second_config)
        .join()
        .expect("线程没 panic")
        .expect("第二次跑失败");
    assert!(first.frames_out > 0 && second.frames_out > 0);

    // 关键断言：跑两次只该有**一个**匿名账号 —— 第二次是复用同一个设备号，
    // 不是又建了个新身份（那样用户会莫名其妙变成另一个人）。
    assert_eq!(harness.account_count(), 1, "同一个设备号不该建出两个账号");
}

#[test]
fn an_account_logs_in_and_then_remembers_the_device() {
    let runtime = runtime();
    let harness = Harness::start(&runtime, &[("alice", "alice-pw")]);
    let db = harness.dir.join("client.db");

    // 第一次：给密码。
    let mut with_password = harness.config(&["--user", "alice", "--password", "alice-pw"], &db);
    with_password.tone = Some(440.0);
    spawn_client(with_password)
        .join()
        .expect("线程没 panic")
        .expect("账号登录失败");

    // 第二次：不给密码 —— 上次登录时服务器下发了设备 token，客户端已经存下来了。
    let mut without_password = harness.config(&["--user", "alice"], &db);
    without_password.tone = Some(440.0);
    let summary = spawn_client(without_password)
        .join()
        .expect("线程没 panic")
        .expect("免密登录失败：设备 token 没有被存下来或没被用上");
    assert!(summary.frames_out > 0);
}

#[test]
fn a_stalled_tls_connection_can_be_cancelled_and_immediately_retried() {
    use tokio::io::AsyncReadExt;
    use tokio::net::TcpListener;
    use tokio::time::timeout;

    let runtime = runtime();
    let harness = Harness::start(&runtime, &[]);
    let db = harness.dir.join("client.db");
    runtime.block_on(async {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let stalled_addr = listener.local_addr().unwrap();
        let mut stalled = harness.config(&[], &db);
        stalled.server = stalled_addr.to_string();
        let cancellation = hushsquad_client::Cancellation::default();
        let old = hushsquad_client::run_with_cancellation(stalled, None, cancellation.clone());
        let server = async {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut byte = [0; 1];
            socket.read_exact(&mut byte).await.unwrap();
            cancellation.cancel();
            let mut retry = harness.config(&[], &db);
            retry.run_for = Some(Duration::from_millis(250));
            retry.tone = Some(440.0);
            let replacement = hushsquad_client::run(retry);
            let closed = async {
                loop {
                    match socket.read(&mut byte).await {
                        Ok(0) => break,
                        Ok(_) => {}
                        Err(error) if error.kind() == std::io::ErrorKind::ConnectionReset => break,
                        Err(error) => panic!("读取已关闭的连接失败：{error}"),
                    }
                }
            };
            let (summary, ()) = tokio::join!(replacement, closed);
            assert!(summary.unwrap().frames_out > 0);
        };
        let (old, ()) = timeout(Duration::from_secs(3), async { tokio::join!(old, server) })
            .await
            .expect("取消和新会话均应在 TLS 期限之前完成");
        assert_eq!(old.unwrap().frames_out, 0);
        assert!(
            store::client::ClientStore::open(&db)
                .unwrap()
                .fingerprint(&stalled_addr.to_string())
                .unwrap()
                .is_none()
        );
    });
}

#[test]
fn passwordless_login_is_scoped_to_the_selected_account_and_address() {
    let runtime = runtime();
    let harness = Harness::start(&runtime, &[("alice", "alice-pw"), ("bob", "bob-pw")]);
    let db = harness.dir.join("client.db");
    let port = harness.control_addr.port();
    let run_account = |user: &str, password: &str, address: String| {
        let mut cfg = harness.config(&["--user", user, "--password", password], &db);
        cfg.server = address;
        cfg.prompt_password = false;
        cfg.run_for = Some(Duration::from_millis(250));
        cfg.tone = Some(440.0);
        runtime.block_on(hushsquad_client::run(cfg))
    };
    let address = format!("localhost:{port}");
    let variant = format!(" LOCALHOST:0{port} ");
    assert!(
        run_account("alice", "alice-pw", address.clone())
            .unwrap()
            .frames_out
            > 0
    );
    let error = run_account("bob", "", variant.clone()).unwrap_err();
    assert!(error.contains("没有这个账号的免密凭据"), "{error}");
    assert!(
        run_account("bob", "bob-pw", variant.clone())
            .unwrap()
            .frames_out
            > 0
    );
    assert!(run_account("alice", "", variant).unwrap().frames_out > 0);
    assert!(run_account("bob", "", address).unwrap().frames_out > 0);
}

#[test]
fn a_wrong_password_is_rejected_before_the_voice_path() {
    let runtime = runtime();
    let harness = Harness::start(&runtime, &[("alice", "alice-pw")]);
    let db = harness.dir.join("client.db");

    let config = harness.config(&["--user", "alice", "--password", "wrong"], &db);
    let error = spawn_client(config)
        .join()
        .expect("线程没 panic")
        .expect_err("错密码必须失败");
    assert!(
        error.contains("拒绝") || error.contains("认证"),
        "报错要说清楚：{error}"
    );

    let server = harness.shared.server.lock().expect("锁没中毒");
    assert_eq!(server.metrics().binds, 0, "没认证成功就不该有语音绑定");
}

#[test]
fn the_certificate_is_remembered_and_a_change_is_refused() {
    let runtime = runtime();
    let harness = Harness::start(&runtime, &[("alice", "alice-pw")]);
    let db = harness.dir.join("client.db");

    // 第一次连：TOFU，记下指纹。
    spawn_client(harness.config(&["--user", "alice", "--password", "alice-pw"], &db))
        .join()
        .expect("线程没 panic")
        .expect("首次连接应当成功（TOFU）");

    // 把记住的指纹改掉，模拟「服务器换了证书」。
    {
        let store = store::client::ClientStore::open(&db).expect("打开本地库");
        let host = harness.control_addr.to_string();
        assert!(
            store.fingerprint(&host).expect("读").is_some(),
            "首次连接应当记下指纹"
        );
        assert!(store.forget(&host).expect("清理测试记录"));
        store.pin_or_get(&host, &[0xAA; 32]).expect("写入测试指纹");
    }

    struct CertificateHost(std::sync::mpsc::Sender<hushsquad_client::control::CertificateChange>);
    impl Host for CertificateHost {
        fn state(&self, _: &StateView) {}
        fn meters(&self, _: &MetersView) {}
        fn net(&self, _: &NetView) {}
        fn accounts(&self, _: &[AccountView]) {}
        fn command(&self) -> Option<Command> {
            None
        }
        fn certificate_changed(&self, change: &hushsquad_client::control::CertificateChange) {
            self.0.send(change.clone()).unwrap();
        }
    }
    let (send, receive) = std::sync::mpsc::channel();
    let config = harness.config(&["--user", "alice", "--password", "alice-pw"], &db);
    let error = runtime
        .block_on(hushsquad_client::run_with(
            config,
            Some(Box::new(CertificateHost(send))),
        ))
        .expect_err("指纹变了必须拒绝");
    assert!(error.contains("指纹变了"), "报错要指出是证书换了：{error}");
    assert!(error.contains("--reset-trust"), "报错要给出下一步：{error}");
    let change = receive.try_recv().expect("外壳收到结构化证书变化");
    assert_eq!(change.addr, harness.control_addr.to_string());
    assert_eq!(change.known, [0xAA; 32]);
    assert_ne!(change.known, change.observed);
    let store = store::client::ClientStore::open(&db).unwrap();
    assert!(
        store
            .replace_fingerprint(&change.addr, &change.known, &change.observed)
            .unwrap()
    );
    assert!(
        !store
            .replace_fingerprint(&change.addr, &change.known, &[0xBB; 32])
            .unwrap()
    );
    spawn_client(harness.config(&["--user", "alice", "--password", "alice-pw"], &db))
        .join()
        .unwrap()
        .expect("确认的新指纹可以正常连接");
}

#[test]
fn an_explicit_ca_still_works() {
    let runtime = runtime();
    let harness = Harness::start(&runtime, &[("alice", "alice-pw")]);
    let db = harness.dir.join("client.db");
    let ca = harness.cert.display().to_string();

    let mut config = harness.config(
        &["--user", "alice", "--password", "alice-pw", "--ca", &ca],
        &db,
    );
    config.tone = Some(440.0);
    let summary = spawn_client(config)
        .join()
        .expect("线程没 panic")
        .expect("--ca 路径应当可用");
    assert!(summary.frames_out > 0);
}

#[test]
fn missing_devices_do_not_block_desktop_login_or_fall_back_to_other_devices() {
    let runtime = runtime();
    let harness = Harness::start(&runtime, &[]);
    let mut config = harness.config(&["--aec"], &harness.dir.join("offline-devices.db"));
    config.no_speaker = false;
    config.no_mic = false;
    config.mic = Some("id:nonexistent-test-microphone".into());
    config.speaker = Some("id:nonexistent-test-speaker".into());
    config.run_for = Some(Duration::from_millis(450));
    let (states, snapshots) = std::sync::mpsc::channel();
    let host = AudioHost {
        local: Arc::default(),
        states,
        ptt_tick: None,
    };
    let summary = runtime
        .block_on(hushsquad_client::run_with(config, Some(Box::new(host))))
        .unwrap();
    let first = snapshots.try_recv().unwrap();
    assert_eq!(first.phase, Phase::InChannel);
    assert!(first.audio.input.is_none() && first.audio.output.is_none());
    assert!(!first.audio.echo_cancellation && first.audio.echo_error.is_none());
    assert_eq!(first.audio.input_fault.unwrap().kind, "retrying");
    assert_eq!(first.audio.output_fault.unwrap().kind, "retrying");
    assert_eq!(summary.frames_out, 0);
}

/// 只打开本机输出，不改系统端点，不发送麦克风内容。可用环境变量选第二个真实设备。
#[test]
#[ignore = "需要支持 48 kHz 的本机扬声器"]
fn hot_swap_output_without_leaving_channel() {
    exercise_devices(false);
}

/// 只连接同进程回环服务器；保持静音及闭听，PTT 不按下，采集内容不进入处理链。
#[test]
#[ignore = "需要支持 48 kHz 的本机麦克风和扬声器"]
fn toggle_echo_and_recover_both_devices_in_channel() {
    exercise_devices(true);
}

fn exercise_devices(test_echo: bool) {
    use std::sync::mpsc;
    struct DeviceHost {
        commands: mpsc::Receiver<Command>,
        states: mpsc::Sender<StateView>,
    }
    impl Host for DeviceHost {
        fn state(&self, state: &StateView) {
            eprintln!(
                "{:?} output={:?} fault={:?} aec={}",
                state.phase,
                state.audio.output,
                state.audio.output_fault,
                state.audio.echo_cancellation
            );
            let _ = self.states.send(state.clone());
        }
        fn command(&self) -> Option<Command> {
            self.commands.try_recv().ok()
        }
        fn local_settings(&self) -> Option<Arc<LocalSettings>> {
            Some(Arc::new(LocalSettings {
                muted: true,
                deafened: true,
                ..Default::default()
            }))
        }
        fn meters(&self, _: &MetersView) {}
        fn net(&self, _: &NetView) {}
        fn accounts(&self, _: &[AccountView]) {}
    }

    let runtime = runtime();
    let harness = Harness::start(&runtime, &[]);
    let mut config = harness.config(&[], &harness.dir.join("switch.db"));
    config.no_speaker = false;
    config.no_mic = !test_echo;
    config.voice = hushsquad_client::VoiceMode::Ptt;
    config.echo_cancellation = test_echo;
    config.probe_interval = None;
    config.run_for = Some(Duration::from_secs(35));
    let (send, commands) = mpsc::channel();
    let (states, snapshots) = mpsc::channel();
    let client = std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(hushsquad_client::run_with(
            config,
            Some(Box::new(DeviceHost { commands, states })),
        ))
    });
    let next = || {
        snapshots
            .recv_timeout(Duration::from_secs(5))
            .expect("未收到设备状态")
    };
    let mut initial = next();
    while initial.phase == Phase::Authenticating {
        initial = next();
    }
    assert_eq!(initial.phase, Phase::InChannel);
    let original = initial.audio.output.as_ref().unwrap();
    assert_eq!(
        initial.audio.echo_cancellation, test_echo,
        "{:?}",
        initial.audio
    );
    let wait_for = |check: fn(&StateView) -> bool| loop {
        let state = next();
        assert_eq!(state.phase, Phase::InChannel);
        assert_eq!(state.self_channel, initial.self_channel);
        assert_eq!(state.self_user_id, initial.self_user_id);
        assert!(state.muted && state.deafened);
        assert!(state.audio.echo_error.is_none());
        if !test_echo {
            assert!(state.audio.input.is_none());
        }
        if state.audio.input.is_none() || state.audio.output.is_none() {
            assert!(!state.audio.echo_cancellation);
        }
        if check(&state) {
            break state;
        }
    };
    if test_echo {
        for enabled in [false, true] {
            send.send(Command::SetEchoCancellation(enabled)).unwrap();
            let state = wait_for(|_| true);
            assert_eq!(state.audio.echo_cancellation, enabled);
            assert_eq!(state.audio.input, initial.audio.input);
            assert_eq!(state.audio.output, initial.audio.output);
            assert_eq!(state.audio.chain, initial.audio.chain);
        }
        send.send(Command::SetAudioDevice {
            input: true,
            selector: Some("id:missing-mic".into()),
        })
        .unwrap();
        wait_for(|s| s.audio.input.is_none() && s.audio.input_fault.is_some());
        send.send(Command::SetAudioDevice {
            input: true,
            selector: None,
        })
        .unwrap();
        let recovered = wait_for(|s| s.audio.input.is_some());
        assert!(recovered.audio.echo_cancellation);
    }
    let select = |selector| {
        send.send(Command::SetAudioDevice {
            input: false,
            selector,
        })
        .unwrap()
    };
    select(Some("id:no-such-output-for-hushsquad-test".to_owned()));
    wait_for(|s| {
        s.audio.output.is_none()
            && s.audio
                .output_fault
                .as_ref()
                .is_some_and(|f| f.kind == "retrying")
    });
    let other = std::env::var("HUSHSQUAD_TEST_SPEAKER").ok().map(|name| {
        audio_io::list_devices()
            .unwrap()
            .outputs
            .into_iter()
            .find(|device| device.name == name && device.selector.is_some())
            .expect("无法找到指定的测试设备")
    });
    for _ in 0..if other.is_some() { 5 } else { 1 } {
        if let Some(other) = &other {
            select(other.selector.clone());
            let state = wait_for(|s| s.audio.output.is_some() && s.audio.output_fault.is_none());
            assert_eq!(state.audio.output.unwrap().name, other.name);
            assert_eq!(state.audio.echo_cancellation, test_echo);
        }
        select(None);
        let back = wait_for(|s| s.audio.output.is_some() && s.audio.output_fault.is_none());
        assert_eq!(back.audio.output.as_ref(), Some(original));
        assert_eq!(back.audio.echo_cancellation, test_echo);
    }
    send.send(Command::Disconnect).unwrap();
    let summary = client.join().unwrap().unwrap();
    assert_eq!(summary.frames_out, 0);
    assert!(summary.mix_frames > 0);
}

struct AudioHost {
    local: Arc<LocalSettings>,
    states: std::sync::mpsc::Sender<StateView>,
    ptt_tick: Option<std::cell::Cell<u64>>,
}

impl Host for AudioHost {
    fn state(&self, state: &StateView) {
        if matches!(state.phase, Phase::Connected | Phase::InChannel) {
            self.states.send(state.clone()).unwrap();
        }
    }

    fn meters(&self, _: &MetersView) {}
    fn net(&self, _: &NetView) {}
    fn accounts(&self, _: &[AccountView]) {}
    fn command(&self) -> Option<Command> {
        let tick = self.ptt_tick.as_ref()?;
        if tick.get() == 20 {
            return Some(Command::Disconnect);
        }
        tick.set(tick.get() + 1);
        None
    }
    fn local_settings(&self) -> Option<Arc<LocalSettings>> {
        Some(Arc::clone(&self.local))
    }
    fn ptt_state(&self) -> Option<PttState> {
        Some(match self.ptt_tick.as_ref()?.get() {
            0..=8 => PttState::default(),
            9..=16 => PttState {
                revision: 1,
                held: true,
            },
            _ => PttState {
                revision: 2,
                held: false,
            },
        })
    }
}

#[test]
fn startup_keeps_a_usable_lobby_and_falls_back_from_a_deleted_room() {
    let runtime = runtime();
    let harness = Harness::start(&runtime, &[]);
    let db = harness.dir.join("startup-client.db");
    {
        let mut server = harness.shared.server.lock().unwrap();
        server.channel_mut(1).unwrap().flags = 8;
    }
    let mut config = harness.config(&[], &db);
    config.channel = "99".to_owned();
    config.run_for = Some(Duration::from_millis(100));
    config.tone = Some(440.0);
    let (states, snapshots) = std::sync::mpsc::channel();
    let host = AudioHost {
        local: Arc::new(LocalSettings::default()),
        states,
        ptt_tick: None,
    };
    let summary = runtime
        .block_on(hushsquad_client::run_with(
            config.clone(),
            Some(Box::new(host)),
        ))
        .expect("只有分组时保留大厅连接");
    let first = snapshots.try_recv().expect("应发布连接成功的大厅状态");
    assert_eq!(first.phase, Phase::Connected);
    assert_eq!(first.self_channel, 0);
    assert_eq!(summary.frames_out, 0);

    let fallback = harness
        .shared
        .server
        .lock()
        .unwrap()
        .add_channel(0, "可用房间");
    let (states, snapshots) = std::sync::mpsc::channel();
    let host = AudioHost {
        local: Arc::new(LocalSettings::default()),
        states,
        ptt_tick: None,
    };
    runtime
        .block_on(hushsquad_client::run_with(config, Some(Box::new(host))))
        .expect("原房不存在时自动进入可用房间");
    let first = snapshots.try_recv().expect("应发布回退后的进房状态");
    assert_eq!(first.phase, Phase::InChannel);
    assert_eq!(first.self_channel, fallback);
}

#[test]
fn reconnect_settings_keep_the_first_voice_frame_muted() {
    let runtime = runtime();
    let harness = Harness::start(&runtime, &[("alice", "alice-pw")]);
    let db = harness.dir.join("reconnecting-client.db");
    let local = Arc::new(LocalSettings {
        muted: true,
        deafened: true,
        ..LocalSettings::default()
    });
    for _ in 0..2 {
        let config = harness.config(
            &[
                "--user",
                "alice",
                "--password",
                "alice-pw",
                "--tone",
                "440",
                "--voice",
                "open",
                "--probe-interval",
                "0",
                "--run-for",
                "1",
            ],
            &db,
        );
        let (states, snapshots) = std::sync::mpsc::channel();
        let host = AudioHost {
            local: Arc::clone(&local),
            states,
            ptt_tick: None,
        };
        let summary = runtime
            .block_on(hushsquad_client::run_with(config, Some(Box::new(host))))
            .expect("连接并加入频道");
        assert_eq!(summary.frames_out, 0, "静音时常开模式也不得发送语音");
        let first = snapshots.try_recv().expect("应发布已进房状态");
        assert!(first.muted && first.deafened, "首个快照应包含本机设置");
        let me = first
            .members
            .iter()
            .find(|member| member.user_id == first.self_user_id)
            .expect("进房后快照含自己的成员状态");
        assert!(me.self_mute && me.self_deaf, "服务器也应已应用自我状态");
    }
}

#[test]
fn push_to_talk_sends_voice_without_replaying_preroll() {
    let runtime = runtime();
    let harness = Harness::start(&runtime, &[]);
    let db = harness.dir.join("ptt-client.db");
    let config = harness.config(
        &[
            "--tone",
            "440",
            "--voice",
            "ptt",
            "--preroll",
            "3",
            "--probe-interval",
            "0",
            "--run-for",
            "1",
        ],
        &db,
    );
    let (states, _snapshots) = std::sync::mpsc::channel();
    let host = AudioHost {
        local: Arc::default(),
        states,
        ptt_tick: Some(std::cell::Cell::new(0)),
    };
    let summary = runtime
        .block_on(hushsquad_client::run_with(config, Some(Box::new(host))))
        .expect("连接并加入频道");
    assert_eq!(summary.preroll_flushes, 0, "PTT 不能补发按下前的帧");
    assert_eq!(summary.gated_frames, 12);
    assert_eq!(summary.keepalives, 0);
    assert_eq!(summary.frames_out, 8, "只发送按住期间的帧");
}
