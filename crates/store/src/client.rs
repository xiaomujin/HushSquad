//! 客户端的本地状态。
//!
//! 四样东西，都在一个库里：
//!
//! | 表 | 内容 |
//! |---|---|
//! | `identity` | 本机设备号（16 字节随机量，匿名登录的凭证） |
//! | `trust` | 每个服务器主机名对应的证书指纹（首次连接时记住，变了就拒） |
//! | `account_token` | 按服务器与账号保存的免密 token |
//! | `settings` | 本机偏好（键值对：按键绑定、说话方式、处理档、视图……） |
//!
//! # 为什么设置是「键值对」而不是一堆列
//!
//! 偏好会一项一项长出来（今天按键，明天设备名，后天面板开合）。每加一项就迁移一次
//! 表结构，会把「库的版本」变成「偏好的版本」——两者根本没有关系。所以这里只存
//! `k/v` 两个字符串列，版本号只在**结构**变的时候才动。
//!
//! # 设备号是「随机量」而不是「硬件指纹」
//!
//! 用 CPU 序列号、主板 UUID 之类做设备号看起来很自然，但那是**永久指纹**：
//! 换不了、删不掉、跨服务可关联，而且重装系统就变。所以这里是一个 32 位的随机串
//! （128 位），用户可以随时删库重来，也可以用 `--device-id` 手动指定。
//!
//! # 信任是 TOFU（首次使用即信任）
//!
//! 记的是证书 DER 的 SHA-256。第一次连某个主机时接受并记下来，以后指纹不一致就拒绝 ——
//! 和 SSH 的 `known_hosts` 一个道理。这样用户不必把 cert.pem 拷来拷去，
//! 而中间人只有在「第一次」才有机会，且会被后续任何一次连接发现。

use std::path::Path;

use rusqlite::{OptionalExtension, params};

use crate::{StoreError, open_database};

const VERSION: i64 = 3;

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS identity (
    k TEXT PRIMARY KEY,
    v BLOB NOT NULL
);
CREATE TABLE IF NOT EXISTS trust (
    host        TEXT PRIMARY KEY,
    fingerprint BLOB NOT NULL,
    first_seen  INTEGER NOT NULL DEFAULT (unixepoch())
);
-- 旧记录没有账号归属，升级后用密码重新获取免密 token。
DROP TABLE IF EXISTS server_token;
CREATE TABLE IF NOT EXISTS account_token (
    host TEXT NOT NULL,
    username TEXT NOT NULL,
    token BLOB NOT NULL,
    PRIMARY KEY (host, username)
);
CREATE TABLE IF NOT EXISTS settings (
    k TEXT PRIMARY KEY,
    v TEXT NOT NULL
);
";

const DEVICE_KEY: &str = "device_id";

/// 客户端本地库。
#[derive(Debug)]
pub struct ClientStore {
    conn: rusqlite::Connection,
}

impl ClientStore {
    /// 打开（必要时新建）。
    pub fn open(path: &Path) -> Result<Self, StoreError> {
        let conn = open_database(path, SCHEMA, VERSION)?;
        // 连接取消必须等已开始的本机写入结束，限制 SQLite 锁等待。
        conn.busy_timeout(std::time::Duration::from_millis(250))?;
        Ok(Self { conn })
    }

    /// 内存库，测试用。
    pub fn open_memory() -> Result<Self, StoreError> {
        let conn = rusqlite::Connection::open_in_memory()?;
        crate::migrate(&conn, SCHEMA, VERSION)?;
        Ok(Self { conn })
    }

    /// 本机设备号；还没生成过就是 `None`。
    pub fn device_id(&self) -> Result<Option<[u8; 16]>, StoreError> {
        let blob: Option<Vec<u8>> = self
            .conn
            .query_row(
                "SELECT v FROM identity WHERE k = ?1",
                params![DEVICE_KEY],
                |row| row.get(0),
            )
            .optional()?;
        Ok(blob.and_then(|bytes| <[u8; 16]>::try_from(bytes.as_slice()).ok()))
    }

    /// 存下设备号。
    pub fn set_device_id(&self, id: &[u8; 16]) -> Result<(), StoreError> {
        self.conn.execute(
            "INSERT INTO identity (k, v) VALUES (?1, ?2) \
             ON CONFLICT(k) DO UPDATE SET v = excluded.v",
            params![DEVICE_KEY, id.as_slice()],
        )?;
        Ok(())
    }

    /// 取一个设备号：没有就生成一个存下来。
    ///
    /// 生成失败（系统随机源不可用）会把错误往上抛，而不是退化成可预测的值 ——
    /// 设备号是身份凭证，可预测等于没有。
    pub fn device_id_or_create(&self) -> Result<[u8; 16], StoreError> {
        if let Some(id) = self.device_id()? {
            return Ok(id);
        }
        let mut id = [0u8; 16];
        getrandom::fill(&mut id).map_err(|e| StoreError::Schema(format!("取随机数失败：{e}")))?;
        self.set_device_id(&id)?;
        Ok(id)
    }

    /// 某个主机记住的证书指纹，兼容旧库中的地址写法。
    pub fn fingerprint(&self, host: &str) -> Result<Option<[u8; 32]>, StoreError> {
        read_fingerprint(&self.conn, &address_key(host)?)
    }

    /// 首次使用时保存指纹，返回该主机实际存储的指纹。
    pub fn pin_or_get(&self, host: &str, fingerprint: &[u8; 32]) -> Result<[u8; 32], StoreError> {
        let host = address_key(host)?;
        let tx = rusqlite::Transaction::new_unchecked(
            &self.conn,
            rusqlite::TransactionBehavior::Immediate,
        )?;
        let pinned = match read_fingerprint(&tx, &host)? {
            Some(pinned) => pinned,
            None => {
                tx.execute(
                    "INSERT INTO trust (host, fingerprint) VALUES (?1, ?2)",
                    params![host, fingerprint.as_slice()],
                )?;
                *fingerprint
            }
        };
        tx.commit()?;
        Ok(pinned)
    }

    /// 读取指定服务器和账号的免密 token。用户名按服务器的精确匹配口径保存。
    pub fn server_token(&self, host: &str, username: &str) -> Result<Option<Vec<u8>>, StoreError> {
        Ok(self
            .conn
            .query_row(
                "SELECT token FROM account_token WHERE host = ?1 AND username = ?2",
                params![address_key(host)?, username],
                |row| row.get(0),
            )
            .optional()?)
    }

    /// 记住指定服务器下发给此账号的设备 token。
    pub fn set_server_token(
        &self,
        host: &str,
        username: &str,
        token: &[u8],
    ) -> Result<(), StoreError> {
        self.conn.execute(
            "INSERT INTO account_token (host, username, token) VALUES (?1, ?2, ?3) \
             ON CONFLICT(host, username) DO UPDATE SET token = excluded.token",
            params![address_key(host)?, username, token],
        )?;
        Ok(())
    }

    /// 将仍与用户核对时相同的旧指纹替换为指定新指纹。
    pub fn replace_fingerprint(
        &self,
        host: &str,
        known: &[u8; 32],
        observed: &[u8; 32],
    ) -> Result<bool, StoreError> {
        let host = address_key(host)?;
        let tx = rusqlite::Transaction::new_unchecked(
            &self.conn,
            rusqlite::TransactionBehavior::Immediate,
        )?;
        if read_fingerprint(&tx, &host)?.as_ref() != Some(known) {
            return Ok(false);
        }
        for (alias, _) in trust_entries(&tx, &host)? {
            tx.execute("DELETE FROM trust WHERE host = ?1", params![alias])?;
        }
        tx.execute(
            "INSERT INTO trust (host, fingerprint) VALUES (?1, ?2)",
            params![host, observed.as_slice()],
        )?;
        tx.commit()?;
        Ok(true)
    }

    /// 移除指定服务器和账号的免密凭据。
    pub fn forget_server_token(&self, host: &str, username: &str) -> Result<bool, StoreError> {
        let changed = self.conn.execute(
            "DELETE FROM account_token WHERE host = ?1 AND username = ?2",
            params![address_key(host)?, username],
        )?;
        Ok(changed > 0)
    }

    /// 忘掉某个主机的信任和全部免密凭据，兼容旧库中的地址写法。
    pub fn forget(&self, host: &str) -> Result<bool, StoreError> {
        let host = address_key(host)?;
        let tx = rusqlite::Transaction::new_unchecked(
            &self.conn,
            rusqlite::TransactionBehavior::Immediate,
        )?;
        let mut changed = false;
        for (alias, _) in trust_entries(&tx, &host)? {
            changed |= tx.execute("DELETE FROM trust WHERE host = ?1", params![alias])? > 0;
        }
        changed |= tx.execute("DELETE FROM account_token WHERE host = ?1", params![host])? > 0;
        tx.commit()?;
        Ok(changed)
    }

    /// 取一个设置项。没存过就是 `None`（调用方给默认值，别在这里编一个）。
    pub fn setting(&self, key: &str) -> Result<Option<String>, StoreError> {
        Ok(self
            .conn
            .query_row("SELECT v FROM settings WHERE k = ?1", params![key], |row| {
                row.get(0)
            })
            .optional()?)
    }

    /// 存一个设置项。
    pub fn set_setting(&self, key: &str, value: &str) -> Result<(), StoreError> {
        self.conn.execute(
            "INSERT INTO settings (k, v) VALUES (?1, ?2) \
             ON CONFLICT(k) DO UPDATE SET v = excluded.v",
            params![key, value],
        )?;
        Ok(())
    }

    /// 一次读全部设置（界面启动时用）。
    pub fn settings(&self) -> Result<Vec<(String, String)>, StoreError> {
        let mut statement = self.conn.prepare("SELECT k, v FROM settings")?;
        let rows = statement.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// 删一个设置项（回到默认值）。
    pub fn forget_setting(&self, key: &str) -> Result<bool, StoreError> {
        let changed = self
            .conn
            .execute("DELETE FROM settings WHERE k = ?1", params![key])?;
        Ok(changed > 0)
    }
}

/// 规范化服务器地址。省略端口或使用裸 IPv6 时，端口为 64738。
pub fn normalize_server_address(text: &str) -> Result<String, String> {
    use std::net::Ipv6Addr;
    const DEFAULT_PORT: u16 = 64738;
    let text = text.trim();
    let invalid = || format!("服务器地址无效：{text:?}");
    let parse_port = |port: &str| {
        if port.is_empty() || !port.bytes().all(|b| b.is_ascii_digit()) {
            return Err(invalid());
        }
        port.parse::<u16>()
            .ok()
            .filter(|port| *port != 0)
            .ok_or_else(invalid)
    };
    if let Some(bracketed) = text.strip_prefix('[') {
        let (ip, rest) = bracketed.split_once(']').ok_or_else(invalid)?;
        let ip = ip.parse::<Ipv6Addr>().map_err(|_| invalid())?;
        let port = if rest.is_empty() {
            DEFAULT_PORT
        } else {
            parse_port(rest.strip_prefix(':').ok_or_else(invalid)?)?
        };
        return Ok(format!("[{ip}]:{port}"));
    }
    if let Ok(ip) = text.parse::<Ipv6Addr>() {
        return Ok(format!("[{ip}]:{DEFAULT_PORT}"));
    }
    let (host, port) = match text.split_once(':') {
        Some((host, port)) => (host, parse_port(port)?),
        None => (text, DEFAULT_PORT),
    };
    // 保留 DNS 根标签：绝对域名不能按系统搜索域补全。
    let name = host.strip_suffix('.').unwrap_or(host);
    if name.is_empty()
        || name.split('.').any(str::is_empty)
        || name
            .chars()
            .any(|c| !(c.is_alphanumeric() || matches!(c, '-' | '_' | '.')))
    {
        return Err(invalid());
    }
    Ok(format!("{}:{port}", host.to_ascii_lowercase()))
}

fn address_key(host: &str) -> Result<String, StoreError> {
    normalize_server_address(host).map_err(StoreError::Schema)
}

fn trust_entries(
    conn: &rusqlite::Connection,
    host: &str,
) -> Result<Vec<(String, Vec<u8>)>, StoreError> {
    let mut statement = conn.prepare("SELECT host, fingerprint FROM trust")?;
    let rows = statement.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, Vec<u8>>(1)?))
    })?;
    let mut entries = Vec::new();
    for row in rows {
        let (alias, bytes) = row?;
        if normalize_server_address(&alias).as_deref() == Ok(host) {
            entries.push((alias, bytes));
        }
    }
    Ok(entries)
}

fn read_fingerprint(
    conn: &rusqlite::Connection,
    host: &str,
) -> Result<Option<[u8; 32]>, StoreError> {
    let mut known = None;
    for (_, bytes) in trust_entries(conn, host)? {
        let fingerprint = <[u8; 32]>::try_from(bytes.as_slice())
            .map_err(|_| StoreError::Schema("证书指纹长度错误".to_owned()))?;
        if known.is_some_and(|previous| previous != fingerprint) {
            return Err(StoreError::Schema(
                "同一地址的旧证书指纹不一致，请核对后忘记信任".to_owned(),
            ));
        }
        known = Some(fingerprint);
    }
    Ok(known)
}

/// 把 16 字节设备号写成人能念的样子：`A1B2-C3D4-E5F6-7890-A1B2-C3D4-E5F6-7890`。
#[must_use]
pub fn format_device_id(id: &[u8; 16]) -> String {
    let mut text = String::with_capacity(40);
    for (index, byte) in id.iter().enumerate() {
        if index > 0 && index % 2 == 0 {
            text.push('-');
        }
        text.push_str(&format!("{byte:02X}"));
    }
    text
}

/// 解析 `--device-id` 的输入：容忍分隔符与大小写。
pub fn parse_device_id(text: &str) -> Result<[u8; 16], String> {
    let hex: String = text
        .chars()
        .filter(|c| !matches!(c, '-' | ' ' | ':' | '_'))
        .collect();
    if hex.len() != 32 {
        return Err(format!(
            "设备号要 32 个十六进制字符（当前 {} 个）：{text}",
            hex.len()
        ));
    }
    let mut id = [0u8; 16];
    for (index, chunk) in hex.as_bytes().as_chunks::<2>().0.iter().enumerate() {
        let pair = std::str::from_utf8(chunk).map_err(|_| "设备号里有非 ASCII 字符".to_owned())?;
        id[index] = u8::from_str_radix(pair, 16)
            .map_err(|_| format!("设备号里有非十六进制字符：{pair}"))?;
    }
    Ok(id)
}

/// 证书 DER 的 SHA-256（信任比对与显示都用它）。
#[must_use]
pub fn fingerprint_of(der: &[u8]) -> [u8; 32] {
    use sha2::{Digest, Sha256};
    Sha256::digest(der).into()
}

/// 指纹写成人能核对的样子（SHA-256 的十六进制，每字节两位）。
#[must_use]
pub fn format_fingerprint(fingerprint: &[u8; 32]) -> String {
    let mut text = String::with_capacity(95);
    for (index, byte) in fingerprint.iter().enumerate() {
        if index > 0 {
            text.push(':');
        }
        text.push_str(&format!("{byte:02X}"));
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_device_id_is_created_once_and_then_stable() {
        let store = ClientStore::open_memory().expect("内存库");
        assert!(store.device_id().expect("读").is_none());
        let first = store.device_id_or_create().expect("生成");
        let second = store.device_id_or_create().expect("再取");
        assert_eq!(first, second, "同一个库必须给出同一个设备号");
        assert_ne!(first, [0u8; 16]);
    }

    #[test]
    fn device_ids_round_trip_through_the_human_format() {
        let id = [
            0xA1, 0xB2, 0xC3, 0xD4, 0xE5, 0xF6, 0x78, 0x90, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66,
            0x77, 0x88,
        ];
        let text = format_device_id(&id);
        assert_eq!(text, "A1B2-C3D4-E5F6-7890-1122-3344-5566-7788");
        assert_eq!(parse_device_id(&text).unwrap(), id);
        // 容忍小写、冒号、空格
        assert_eq!(
            parse_device_id("a1b2 c3d4:e5f6_7890 1122 3344 5566 7788").unwrap(),
            id
        );
        assert!(parse_device_id("too-short").is_err());
        assert!(parse_device_id(&"Z".repeat(32)).is_err());
    }

    #[test]
    fn trust_is_per_host_and_can_be_forgotten() {
        let store = ClientStore::open_memory().expect("内存库");
        let fingerprint = [5u8; 32];
        assert!(store.fingerprint("a.example:64738").unwrap().is_none());
        assert_eq!(
            store.pin_or_get("a.example:64738", &fingerprint).unwrap(),
            fingerprint
        );
        assert_eq!(
            store.pin_or_get("a.example:64738", &[6; 32]).unwrap(),
            fingerprint
        );
        assert_eq!(
            store.fingerprint("a.example:64738").unwrap(),
            Some(fingerprint)
        );
        assert!(
            store.fingerprint("b.example:64738").unwrap().is_none(),
            "信任是按主机记的，不能串台"
        );
        assert!(store.forget("a.example:64738").unwrap());
        assert!(store.fingerprint("a.example:64738").unwrap().is_none());
    }

    #[test]
    fn concurrent_first_connections_keep_one_fingerprint() {
        let path = std::env::temp_dir().join(format!(
            "hushsquad-tofu-{}-{:?}.db",
            std::process::id(),
            std::thread::current().id()
        ));
        let host = "a.example:64738";
        let first = ClientStore::open(&path).unwrap();
        let second = ClientStore::open(&path).unwrap();
        let barrier = std::sync::Barrier::new(2);
        let (left, right) = std::thread::scope(|scope| {
            let barrier = &barrier;
            let worker = scope.spawn(move || {
                barrier.wait();
                second.pin_or_get(host, &[2; 32]).unwrap()
            });
            barrier.wait();
            (
                first.pin_or_get(host, &[1; 32]).unwrap(),
                worker.join().unwrap(),
            )
        });
        assert_eq!(left, right);
        assert!(left == [1; 32] || left == [2; 32]);
        assert_eq!(first.fingerprint(host).unwrap(), Some(left));
        drop(first);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn replacing_a_pin_and_forgetting_a_single_account_are_independent() {
        let store = ClientStore::open_memory().unwrap();
        let host = "voice.example:64738";
        store.pin_or_get(host, &[1; 32]).unwrap();
        store.set_server_token(host, "alice", &[4]).unwrap();
        store.set_server_token(host, "bob", &[5]).unwrap();
        assert!(
            store
                .replace_fingerprint("Voice.Example", &[1; 32], &[2; 32])
                .unwrap()
        );
        assert!(!store.replace_fingerprint(host, &[1; 32], &[3; 32]).unwrap());
        assert_eq!(store.server_token(host, "alice").unwrap(), Some(vec![4]));
        assert!(store.forget_server_token("Voice.Example", "alice").unwrap());
        assert_eq!(store.server_token(host, "alice").unwrap(), None);
        assert_eq!(store.server_token(host, "bob").unwrap(), Some(vec![5]));
        assert_eq!(store.fingerprint(host).unwrap(), Some([2; 32]));
    }

    #[test]
    fn server_tokens_are_per_account_and_share_a_normalized_address() {
        let store = ClientStore::open_memory().unwrap();
        store
            .set_server_token(" Voice.Example ", "Alice", &[1])
            .unwrap();
        store
            .set_server_token("voice.example:64738", "Bob", &[2])
            .unwrap();
        assert_eq!(
            store.server_token("voice.example:064738", "Alice").unwrap(),
            Some(vec![1])
        );
        assert_eq!(
            store.server_token("VOICE.EXAMPLE", "Bob").unwrap(),
            Some(vec![2])
        );
        assert!(
            store
                .server_token("voice.example", "alice")
                .unwrap()
                .is_none()
        );
        assert!(
            store
                .server_token("voice.example:64739", "Alice")
                .unwrap()
                .is_none()
        );
        assert!(store.forget("Voice.Example").unwrap());
        assert!(
            store
                .server_token("voice.example", "Alice")
                .unwrap()
                .is_none()
        );
        assert!(
            store
                .server_token("voice.example", "Bob")
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn old_address_spelling_keeps_its_pin_until_explicitly_forgotten() {
        let store = ClientStore::open_memory().unwrap();
        let fingerprint = [1u8; 32];
        store
            .conn
            .execute(
                "INSERT INTO trust(host, fingerprint) VALUES (?1, ?2)",
                params!["VOICE.EXAMPLE:064738", fingerprint.as_slice()],
            )
            .unwrap();
        assert_eq!(
            store.fingerprint("voice.example").unwrap(),
            Some(fingerprint)
        );
        assert_eq!(
            store.pin_or_get("voice.example", &[2; 32]).unwrap(),
            fingerprint
        );
        assert!(store.forget("voice.example:64738").unwrap());
        assert_eq!(store.fingerprint("voice.example").unwrap(), None);
    }

    #[test]
    fn v2_unattributed_tokens_do_not_survive_as_credentials() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE server_token(host TEXT PRIMARY KEY, token BLOB);
            INSERT INTO server_token VALUES ('voice.example:64738', x'1234');
            PRAGMA user_version = 2;",
        )
        .unwrap();
        crate::migrate(&conn, SCHEMA, VERSION).unwrap();
        let store = ClientStore { conn };
        assert!(
            store
                .server_token("voice.example", "alice")
                .unwrap()
                .is_none()
        );
        assert!(
            store
                .server_token("voice.example", "bob")
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn settings_round_trip_and_can_be_forgotten() {
        let store = ClientStore::open_memory().expect("内存库");
        assert!(
            store.setting("ptt_key").unwrap().is_none(),
            "没存过就是 None"
        );
        store.set_setting("ptt_key", "control+space").unwrap();
        store.set_setting("ptt_key", "alt+KeyV").unwrap();
        assert_eq!(
            store.setting("ptt_key").unwrap().as_deref(),
            Some("alt+KeyV"),
            "同一个键要覆盖，不是插两行"
        );
        assert!(store.setting("voice_mode").unwrap().is_none(), "不能串键");
        assert!(store.forget_setting("ptt_key").unwrap());
        assert!(store.setting("ptt_key").unwrap().is_none());
        assert!(
            !store.forget_setting("ptt_key").unwrap(),
            "删两遍第二遍是没动"
        );
    }

    /// v1 的客户端库（没有 `settings` 表）升上来之后：设备号还在、能存设置。
    #[test]
    fn a_v1_client_database_gains_settings_without_losing_the_device_id() {
        const V1: &str = "
        CREATE TABLE identity (
            k TEXT PRIMARY KEY,
            v BLOB NOT NULL
        );
        CREATE TABLE trust (
            host        TEXT PRIMARY KEY,
            fingerprint BLOB NOT NULL,
            first_seen  INTEGER NOT NULL DEFAULT (unixepoch())
        );
        CREATE TABLE server_token (
            host  TEXT PRIMARY KEY,
            token BLOB NOT NULL
        );
        ";
        let path = std::env::temp_dir().join(format!(
            "hushsquad-client-v1-{}-{:?}.db",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_file(&path);
        {
            let conn = rusqlite::Connection::open(&path).unwrap();
            conn.execute_batch(V1).unwrap();
            conn.execute_batch("PRAGMA user_version = 1").unwrap();
            conn.execute(
                "INSERT INTO identity (k, v) VALUES ('device_id', ?1)",
                params![[7u8; 16].as_slice()],
            )
            .unwrap();
        }
        let store = ClientStore::open(&path).unwrap();
        assert_eq!(
            store.device_id().unwrap(),
            Some([7u8; 16]),
            "升级不能把身份弄丢"
        );
        store.set_setting("ptt_key", "alt+KeyV").unwrap();
        assert_eq!(
            store.setting("ptt_key").unwrap().as_deref(),
            Some("alt+KeyV")
        );
        let version: i64 = store
            .conn
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .unwrap();
        assert_eq!(version, VERSION, "迁移之后版本号要写回去");
        drop(store);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn fingerprints_are_sha256_and_print_as_colons() {
        let fingerprint = fingerprint_of(b"hello");
        // sha256("hello") 的前 4 字节
        assert_eq!(&fingerprint[..4], &[0x2c, 0xf2, 0x4d, 0xba]);
        let text = format_fingerprint(&fingerprint);
        assert!(text.starts_with("2C:F2:4D:BA:"));
        assert_eq!(text.split(':').count(), 32);
    }
}
