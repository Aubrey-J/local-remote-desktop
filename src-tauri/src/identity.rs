//! 设备身份：每台设备一对 ed25519 密钥，用于双向挑战应答和按公钥的信任管理。
//!
//! 握手（所有签名消息都带域前缀，并同时绑定双方公钥与双方随机数）：
//! 1. 控制端 → 被控端：`hello`，带控制端公钥和随机数 `cn`。
//! 2. 被控端 → 控制端：`challenge`，带被控端公钥、随机数 `an`，以及被控端对
//!    `agent 域 | cn | an | 控制端公钥 | 被控端公钥` 的签名。
//! 3. 控制端校验被控端签名（并与本机记录的指纹比对），回复对
//!    `controller 域 | 同样内容` 的签名；被控端校验后才进入批准流程。
//!
//! 信任只绑定公钥，不再依赖 IP 地址。

use std::{
    fs,
    path::{Path, PathBuf},
    sync::Mutex,
    time::{SystemTime, UNIX_EPOCH},
};

use ed25519_dalek::{Signature, Signer, SigningKey, Verifier, VerifyingKey};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tauri::{AppHandle, Manager};

const AUTH_DOMAIN_AGENT: &[u8] = b"lantern-auth-v1/agent";
const AUTH_DOMAIN_CONTROLLER: &[u8] = b"lantern-auth-v1/controller";
const MAX_TRUSTED_CONTROLLERS: usize = 256;

static IDENTITY: Mutex<Option<SigningKey>> = Mutex::new(None);

fn random_bytes() -> Result<[u8; 32], String> {
    let mut bytes = [0_u8; 32];
    getrandom::fill(&mut bytes).map_err(|error| format!("无法生成随机数：{error}"))?;
    Ok(bytes)
}

pub fn random_nonce_hex() -> Result<String, String> {
    Ok(hex::encode(random_bytes()?))
}

fn parse_hex32(value: &str, what: &str) -> Result<[u8; 32], String> {
    let bytes = hex::decode(value).map_err(|_| format!("{what}格式无效"))?;
    bytes
        .try_into()
        .map_err(|_| format!("{what}长度无效"))
}

/// 公钥指纹：SHA-256 前 10 字节，大写十六进制，每 4 位一组，例如 `A1B2-C3D4-E5F6-0718-293A`。
pub fn fingerprint_of(public_key: &[u8; 32]) -> String {
    let digest = Sha256::digest(public_key);
    let text = hex::encode_upper(&digest[..10]);
    text.as_bytes()
        .chunks(4)
        .map(|chunk| String::from_utf8_lossy(chunk).into_owned())
        .collect::<Vec<_>>()
        .join("-")
}

fn identity_path(app: &AppHandle) -> Result<PathBuf, String> {
    let mut path = app
        .path()
        .app_local_data_dir()
        .map_err(|error| format!("无法定位设备密钥目录：{error}"))?;
    path.push("device-identity.json");
    Ok(path)
}

#[derive(Serialize, Deserialize)]
struct StoredIdentity {
    version: u32,
    secret_key: String,
}

fn load_or_create_signing_key(path: &Path) -> Result<SigningKey, String> {
    match fs::read_to_string(path) {
        Ok(contents) => {
            let stored: StoredIdentity = serde_json::from_str(&contents)
                .map_err(|error| format!("设备密钥文件格式无效：{error}"))?;
            let secret = parse_hex32(&stored.secret_key, "设备密钥")?;
            Ok(SigningKey::from_bytes(&secret))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let secret = random_bytes()?;
            let contents = serde_json::to_vec_pretty(&StoredIdentity {
                version: 1,
                secret_key: hex::encode(secret),
            })
            .map_err(|error| format!("无法序列化设备密钥：{error}"))?;
            write_private_file(path, &contents)?;
            Ok(SigningKey::from_bytes(&secret))
        }
        Err(error) => Err(format!("无法读取设备密钥：{error}")),
    }
}

/// 以仅当前用户可读写的权限写入（Unix 为 0600；Windows 沿用用户目录的访问控制）。
fn write_private_file(path: &Path, contents: &[u8]) -> Result<(), String> {
    use std::io::Write;
    let directory = path
        .parent()
        .ok_or_else(|| "设备密钥存储路径无效".to_string())?;
    fs::create_dir_all(directory).map_err(|error| format!("无法创建设备密钥目录：{error}"))?;
    let temporary = path.with_extension("tmp");
    let mut options = fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options
        .open(&temporary)
        .map_err(|error| format!("无法保存设备密钥：{error}"))?;
    file.write_all(contents)
        .and_then(|()| file.sync_all())
        .map_err(|error| format!("无法保存设备密钥：{error}"))?;
    drop(file);
    #[cfg(windows)]
    if path.exists() {
        fs::remove_file(path).map_err(|error| format!("无法更新设备密钥：{error}"))?;
    }
    fs::rename(&temporary, path).map_err(|error| format!("无法应用设备密钥：{error}"))
}

fn signing_key(app: &AppHandle) -> Result<SigningKey, String> {
    let mut cached = IDENTITY
        .lock()
        .map_err(|_| "设备密钥状态不可用".to_string())?;
    if let Some(key) = cached.as_ref() {
        return Ok(key.clone());
    }
    let key = load_or_create_signing_key(&identity_path(app)?)?;
    *cached = Some(key.clone());
    Ok(key)
}

fn auth_message(
    domain: &[u8],
    controller_nonce: &[u8; 32],
    agent_nonce: &[u8; 32],
    controller_key: &[u8; 32],
    agent_key: &[u8; 32],
) -> Vec<u8> {
    let mut message = Vec::with_capacity(domain.len() + 32 * 4);
    message.extend_from_slice(domain);
    message.extend_from_slice(controller_nonce);
    message.extend_from_slice(agent_nonce);
    message.extend_from_slice(controller_key);
    message.extend_from_slice(agent_key);
    message
}

fn verify_signature(public_key: &[u8; 32], message: &[u8], signature_hex: &str) -> Result<(), String> {
    let key = VerifyingKey::from_bytes(public_key).map_err(|_| "设备公钥无效".to_string())?;
    let signature: [u8; 64] = hex::decode(signature_hex)
        .map_err(|_| "签名格式无效".to_string())?
        .try_into()
        .map_err(|_| "签名长度无效".to_string())?;
    key.verify(message, &Signature::from_bytes(&signature))
        .map_err(|_| "设备身份验证失败".to_string())
}

// ---------------------------------------------------------------- 被控端

pub struct AgentChallenge {
    pub agent_public_key: String,
    pub agent_nonce: String,
    pub agent_signature: String,
}

/// 被控端：对控制端的 hello 生成挑战应答（附带被控端自己的签名，供控制端验证被控端身份）。
fn build_agent_challenge(
    key: &SigningKey,
    controller_public_key: &str,
    controller_nonce: &str,
) -> Result<AgentChallenge, String> {
    let controller_key = parse_hex32(controller_public_key, "控制端公钥")?;
    VerifyingKey::from_bytes(&controller_key).map_err(|_| "控制端公钥无效".to_string())?;
    let controller_nonce = parse_hex32(controller_nonce, "控制端随机数")?;
    let agent_nonce = random_bytes()?;
    let agent_key = key.verifying_key().to_bytes();
    let message = auth_message(
        AUTH_DOMAIN_AGENT,
        &controller_nonce,
        &agent_nonce,
        &controller_key,
        &agent_key,
    );
    Ok(AgentChallenge {
        agent_public_key: hex::encode(agent_key),
        agent_nonce: hex::encode(agent_nonce),
        agent_signature: hex::encode(key.sign(&message).to_bytes()),
    })
}

pub fn agent_challenge(
    app: &AppHandle,
    controller_public_key: &str,
    controller_nonce: &str,
) -> Result<AgentChallenge, String> {
    build_agent_challenge(&signing_key(app)?, controller_public_key, controller_nonce)
}

/// 被控端：校验控制端对挑战的签名，确认对方确实持有其声明的私钥。
pub fn verify_controller_auth(
    controller_public_key: &str,
    controller_nonce: &str,
    agent_public_key: &str,
    agent_nonce: &str,
    signature: &str,
) -> Result<(), String> {
    let controller_key = parse_hex32(controller_public_key, "控制端公钥")?;
    let message = auth_message(
        AUTH_DOMAIN_CONTROLLER,
        &parse_hex32(controller_nonce, "控制端随机数")?,
        &parse_hex32(agent_nonce, "被控端随机数")?,
        &controller_key,
        &parse_hex32(agent_public_key, "被控端公钥")?,
    );
    verify_signature(&controller_key, &message, signature)
}

pub fn fingerprint_of_hex(public_key: &str) -> Result<String, String> {
    Ok(fingerprint_of(&parse_hex32(public_key, "设备公钥")?))
}

// ---------------------------------------------------------------- 控制端

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct IdentityInfo {
    public_key: String,
    fingerprint: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HandshakeStart {
    public_key: String,
    fingerprint: String,
    nonce: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HandshakeResponse {
    signature: String,
    agent_fingerprint: String,
}

fn respond_to_agent_challenge(
    key: &SigningKey,
    controller_nonce: &str,
    agent_public_key: &str,
    agent_nonce: &str,
    agent_signature: &str,
) -> Result<HandshakeResponse, String> {
    let controller_nonce = parse_hex32(controller_nonce, "控制端随机数")?;
    let agent_key = parse_hex32(agent_public_key, "被控端公钥")?;
    let agent_nonce = parse_hex32(agent_nonce, "被控端随机数")?;
    let controller_key = key.verifying_key().to_bytes();
    let agent_message = auth_message(
        AUTH_DOMAIN_AGENT,
        &controller_nonce,
        &agent_nonce,
        &controller_key,
        &agent_key,
    );
    verify_signature(&agent_key, &agent_message, agent_signature)
        .map_err(|_| "被控端身份验证失败".to_string())?;
    let message = auth_message(
        AUTH_DOMAIN_CONTROLLER,
        &controller_nonce,
        &agent_nonce,
        &controller_key,
        &agent_key,
    );
    Ok(HandshakeResponse {
        signature: hex::encode(key.sign(&message).to_bytes()),
        agent_fingerprint: fingerprint_of(&agent_key),
    })
}

#[tauri::command]
pub fn get_local_identity(app: AppHandle) -> Result<IdentityInfo, String> {
    let public_key = signing_key(&app)?.verifying_key().to_bytes();
    Ok(IdentityInfo {
        fingerprint: fingerprint_of(&public_key),
        public_key: hex::encode(public_key),
    })
}

#[tauri::command]
pub fn identity_begin_handshake(app: AppHandle) -> Result<HandshakeStart, String> {
    let public_key = signing_key(&app)?.verifying_key().to_bytes();
    Ok(HandshakeStart {
        fingerprint: fingerprint_of(&public_key),
        public_key: hex::encode(public_key),
        nonce: random_nonce_hex()?,
    })
}

#[tauri::command]
pub fn identity_respond_to_challenge(
    app: AppHandle,
    nonce: String,
    agent_public_key: String,
    agent_nonce: String,
    agent_signature: String,
) -> Result<HandshakeResponse, String> {
    respond_to_agent_challenge(
        &signing_key(&app)?,
        &nonce,
        &agent_public_key,
        &agent_nonce,
        &agent_signature,
    )
}

// ---------------------------------------------------------------- 信任存储

#[derive(Clone, Serialize, Deserialize, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct TrustedController {
    pub public_key: String,
    pub fingerprint: String,
    pub name: String,
    pub trusted_at: u64,
    #[serde(default)]
    pub last_seen: Option<u64>,
    #[serde(default)]
    pub last_ip: Option<String>,
}

fn unix_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

fn trust_store_path(app: &AppHandle) -> Result<PathBuf, String> {
    let mut path = app
        .path()
        .app_local_data_dir()
        .map_err(|error| format!("无法定位信任设备存储目录：{error}"))?;
    path.push("trusted-controllers.json");
    migrate_legacy_ip_trust(&path);
    Ok(path)
}

/// 旧版按 IP 信任的名单不再生效（IP 可能轮换给别的设备）；改名保留，便于用户自行查阅。
fn migrate_legacy_ip_trust(store_path: &Path) {
    let Some(directory) = store_path.parent() else {
        return;
    };
    let legacy = directory.join("trusted-devices.json");
    if legacy.exists() {
        let _ = fs::rename(&legacy, directory.join("trusted-devices.legacy.json"));
    }
}

fn read_trusted(path: &Path) -> Result<Vec<TrustedController>, String> {
    match fs::read_to_string(path) {
        Ok(contents) => serde_json::from_str(&contents)
            .map_err(|error| format!("信任设备列表格式无效：{error}")),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(error) => Err(format!("无法读取信任设备列表：{error}")),
    }
}

fn write_trusted(path: &Path, list: &[TrustedController]) -> Result<(), String> {
    let contents = serde_json::to_vec_pretty(list)
        .map_err(|error| format!("无法序列化信任设备列表：{error}"))?;
    write_private_file(path, &contents).map_err(|error| error.replace("设备密钥", "信任设备列表"))
}

fn is_trusted_in(path: &Path, public_key: &str) -> Result<bool, String> {
    Ok(read_trusted(path)?
        .iter()
        .any(|entry| entry.public_key == public_key))
}

fn add_trusted_in(
    path: &Path,
    public_key: &str,
    name: &str,
    ip: Option<String>,
) -> Result<(), String> {
    let mut list = read_trusted(path)?;
    let now = unix_seconds();
    if let Some(entry) = list.iter_mut().find(|entry| entry.public_key == public_key) {
        entry.name = name.to_string();
        entry.last_seen = Some(now);
        entry.last_ip = ip;
    } else {
        if list.len() >= MAX_TRUSTED_CONTROLLERS {
            return Err("信任设备数量已达上限，请先移除不再使用的设备".to_string());
        }
        list.push(TrustedController {
            public_key: public_key.to_string(),
            fingerprint: fingerprint_of_hex(public_key)?,
            name: name.to_string(),
            trusted_at: now,
            last_seen: Some(now),
            last_ip: ip,
        });
    }
    write_trusted(path, &list)
}

/// 已信任设备再次连接时刷新名称、最近连接时间和来源 IP（只用于展示）。
fn touch_trusted_in(path: &Path, public_key: &str, name: &str, ip: &str) -> Result<(), String> {
    let mut list = read_trusted(path)?;
    let Some(entry) = list.iter_mut().find(|entry| entry.public_key == public_key) else {
        return Ok(());
    };
    entry.name = name.to_string();
    entry.last_seen = Some(unix_seconds());
    entry.last_ip = Some(ip.to_string());
    write_trusted(path, &list)
}

fn remove_trusted_in(path: &Path, fingerprint: &str) -> Result<(), String> {
    let mut list = read_trusted(path)?;
    list.retain(|entry| entry.fingerprint != fingerprint);
    write_trusted(path, &list)
}

pub fn is_trusted(app: &AppHandle, public_key: &str) -> Result<bool, String> {
    is_trusted_in(&trust_store_path(app)?, public_key)
}

pub fn add_trusted(
    app: &AppHandle,
    public_key: &str,
    name: &str,
    ip: Option<String>,
) -> Result<(), String> {
    add_trusted_in(&trust_store_path(app)?, public_key, name, ip)
}

pub fn touch_trusted(app: &AppHandle, public_key: &str, name: &str, ip: &str) -> Result<(), String> {
    touch_trusted_in(&trust_store_path(app)?, public_key, name, ip)
}

#[tauri::command]
pub fn get_trusted_devices(app: AppHandle) -> Result<Vec<TrustedController>, String> {
    let mut list = read_trusted(&trust_store_path(&app)?)?;
    list.sort_by(|a, b| b.last_seen.cmp(&a.last_seen));
    Ok(list)
}

#[tauri::command]
pub fn remove_trusted_device(app: AppHandle, fingerprint: String) -> Result<(), String> {
    remove_trusted_in(&trust_store_path(&app)?, &fingerprint)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(seed: u8) -> SigningKey {
        SigningKey::from_bytes(&[seed; 32])
    }

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("lantern-identity-{name}-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// 完整握手：控制端 hello → 被控端 challenge → 控制端应答 → 被控端校验。
    fn handshake(controller: &SigningKey, agent: &SigningKey) -> (String, String, String, String, HandshakeResponse) {
        let controller_pk = hex::encode(controller.verifying_key().to_bytes());
        let controller_nonce = random_nonce_hex().unwrap();
        let challenge = build_agent_challenge(agent, &controller_pk, &controller_nonce).unwrap();
        let response = respond_to_agent_challenge(
            controller,
            &controller_nonce,
            &challenge.agent_public_key,
            &challenge.agent_nonce,
            &challenge.agent_signature,
        )
        .unwrap();
        (
            controller_pk,
            controller_nonce,
            challenge.agent_public_key,
            challenge.agent_nonce,
            response,
        )
    }

    #[test]
    fn handshake_succeeds_and_both_sides_agree_on_fingerprints() {
        let (controller, agent) = (key(1), key(2));
        let (controller_pk, controller_nonce, agent_pk, agent_nonce, response) =
            handshake(&controller, &agent);
        verify_controller_auth(&controller_pk, &controller_nonce, &agent_pk, &agent_nonce, &response.signature)
            .unwrap();
        assert_eq!(response.agent_fingerprint, fingerprint_of_hex(&agent_pk).unwrap());
    }

    #[test]
    fn fingerprint_has_five_groups_of_four_hex_digits() {
        let fingerprint = fingerprint_of(&[7; 32]);
        let groups: Vec<_> = fingerprint.split('-').collect();
        assert_eq!(groups.len(), 5);
        assert!(groups.iter().all(|group| group.len() == 4
            && group.chars().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_lowercase())));
    }

    #[test]
    fn controller_cannot_claim_someone_elses_public_key() {
        // 攻击者声称持有受信任控制端的公钥，但只能用自己的私钥签名。
        let (trusted, attacker, agent) = (key(1), key(3), key(2));
        let trusted_pk = hex::encode(trusted.verifying_key().to_bytes());
        let controller_nonce = random_nonce_hex().unwrap();
        let challenge = build_agent_challenge(&agent, &trusted_pk, &controller_nonce).unwrap();
        // 攻击者按协议用自己的密钥签名同一消息。
        let forged = respond_to_agent_challenge(
            &attacker,
            &controller_nonce,
            &challenge.agent_public_key,
            &challenge.agent_nonce,
            &challenge.agent_signature,
        );
        // 被控端签名绑定了受信任公钥，攻击者的公钥不同，验证被控端签名时就会失败。
        assert!(forged.is_err());
        // 即便绕过，用攻击者私钥产生的控制端签名也过不了受信任公钥的校验。
        let message = auth_message(
            AUTH_DOMAIN_CONTROLLER,
            &parse_hex32(&controller_nonce, "n").unwrap(),
            &parse_hex32(&challenge.agent_nonce, "n").unwrap(),
            &parse_hex32(&trusted_pk, "k").unwrap(),
            &parse_hex32(&challenge.agent_public_key, "k").unwrap(),
        );
        let signature = hex::encode(attacker.sign(&message).to_bytes());
        assert!(verify_controller_auth(
            &trusted_pk,
            &controller_nonce,
            &challenge.agent_public_key,
            &challenge.agent_nonce,
            &signature
        )
        .is_err());
    }

    #[test]
    fn controller_rejects_agent_with_tampered_or_replayed_signature() {
        let (controller, agent) = (key(1), key(2));
        let controller_pk = hex::encode(controller.verifying_key().to_bytes());
        let nonce = random_nonce_hex().unwrap();
        let challenge = build_agent_challenge(&agent, &controller_pk, &nonce).unwrap();
        // 篡改被控端随机数。
        let other_nonce = random_nonce_hex().unwrap();
        assert!(respond_to_agent_challenge(
            &controller, &nonce, &challenge.agent_public_key, &other_nonce, &challenge.agent_signature
        )
        .is_err());
        // 旧会话的应答不能用于新会话（控制端随机数不同）。
        let new_nonce = random_nonce_hex().unwrap();
        assert!(respond_to_agent_challenge(
            &controller,
            &new_nonce,
            &challenge.agent_public_key,
            &challenge.agent_nonce,
            &challenge.agent_signature
        )
        .is_err());
    }

    #[test]
    fn malformed_inputs_are_rejected() {
        let agent = key(2);
        assert!(build_agent_challenge(&agent, "zz", "00").is_err());
        assert!(build_agent_challenge(&agent, &"00".repeat(31), &"00".repeat(32)).is_err());
        assert!(parse_hex32(&"ab".repeat(32), "x").is_ok());
    }

    #[test]
    fn signing_key_is_created_once_and_reloaded() {
        let dir = temp_dir("key");
        let path = dir.join("device-identity.json");
        let first = load_or_create_signing_key(&path).unwrap();
        let second = load_or_create_signing_key(&path).unwrap();
        assert_eq!(first.to_bytes(), second.to_bytes());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        }
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn trust_store_is_keyed_by_public_key_not_ip() {
        let dir = temp_dir("trust");
        let path = dir.join("trusted-controllers.json");
        let alice = hex::encode(key(1).verifying_key().to_bytes());
        let mallory = hex::encode(key(9).verifying_key().to_bytes());
        add_trusted_in(&path, &alice, "Alice", Some("192.168.1.20".into())).unwrap();
        assert!(is_trusted_in(&path, &alice).unwrap());
        // 同一个 IP 上换成别的设备，不会被信任。
        assert!(!is_trusted_in(&path, &mallory).unwrap());
        // 重复信任只更新，不重复添加。
        add_trusted_in(&path, &alice, "Alice 的电脑", Some("192.168.1.99".into())).unwrap();
        let list = read_trusted(&path).unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].name, "Alice 的电脑");
        assert_eq!(list[0].last_ip.as_deref(), Some("192.168.1.99"));
        // 对未信任设备 touch 不会把它加进名单。
        touch_trusted_in(&path, &mallory, "Mallory", "192.168.1.20").unwrap();
        assert_eq!(read_trusted(&path).unwrap().len(), 1);
        // 撤销。
        remove_trusted_in(&path, &fingerprint_of_hex(&alice).unwrap()).unwrap();
        assert!(!is_trusted_in(&path, &alice).unwrap());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn legacy_ip_trust_file_is_retired() {
        let dir = temp_dir("legacy");
        fs::write(dir.join("trusted-devices.json"), r#"["192.168.1.20"]"#).unwrap();
        migrate_legacy_ip_trust(&dir.join("trusted-controllers.json"));
        assert!(!dir.join("trusted-devices.json").exists());
        assert!(dir.join("trusted-devices.legacy.json").exists());
        fs::remove_dir_all(dir).unwrap();
    }
}
